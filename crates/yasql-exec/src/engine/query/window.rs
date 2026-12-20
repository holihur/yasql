use super::*;

pub(crate) fn expr_contains_window(e: &Expr) -> bool {
    match e {
        Expr::Window { .. } => true,
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Subquery(_) | Expr::Default => false,
        Expr::Row(items) => items.iter().any(expr_contains_window),
        Expr::Bin(l, _, r) => expr_contains_window(l) || expr_contains_window(r),
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            expr_contains_window(x)
        }
        Expr::Like(a, b, _) => expr_contains_window(a) || expr_contains_window(b),
        Expr::In(a, list, _) => expr_contains_window(a) || list.iter().any(expr_contains_window),
        Expr::Between(a, b, c, _) => {
            expr_contains_window(a) || expr_contains_window(b) || expr_contains_window(c)
        }
        Expr::Func(_, args) => args.iter().any(expr_contains_window),
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            operand
                .as_ref()
                .map(|x| expr_contains_window(x))
                .unwrap_or(false)
                || whens
                    .iter()
                    .any(|(c, v)| expr_contains_window(c) || expr_contains_window(v))
                || default
                    .as_ref()
                    .map(|x| expr_contains_window(x))
                    .unwrap_or(false)
        }
        Expr::InSubquery { lhs, .. } => expr_contains_window(lhs),
    }
}

pub(crate) fn collect_windows(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Window { .. } => {
            let key = expr_text(e);
            if !out.iter().any(|x| expr_text(x) == key) {
                out.push(e.clone());
            }
        }
        Expr::Bin(l, _, r) => {
            collect_windows(l, out);
            collect_windows(r, out);
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            collect_windows(x, out)
        }
        Expr::Like(a, b, _) => {
            collect_windows(a, out);
            collect_windows(b, out);
        }
        Expr::In(a, list, _) => {
            collect_windows(a, out);
            for x in list {
                collect_windows(x, out);
            }
        }
        Expr::Between(a, b, c, _) => {
            collect_windows(a, out);
            collect_windows(b, out);
            collect_windows(c, out);
        }
        Expr::Func(_, args) => {
            for a in args {
                collect_windows(a, out);
            }
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            if let Some(o) = operand {
                collect_windows(o, out);
            }
            for (c, v) in whens {
                collect_windows(c, out);
                collect_windows(v, out);
            }
            if let Some(d) = default {
                collect_windows(d, out);
            }
        }
        Expr::InSubquery { lhs, .. } => collect_windows(lhs, out),
        Expr::Row(items) => {
            for it in items {
                collect_windows(it, out);
            }
        }
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Subquery(_) | Expr::Default => {}
    }
}

pub(crate) fn select_windows(sel: &SelectStmt) -> Vec<Expr> {
    let mut out = Vec::new();
    for item in &sel.items {
        if let SelectItem::Expr(e, _) = item {
            collect_windows(e, &mut out);
        }
    }
    out
}

pub(crate) fn substitute_windows(e: &Expr, map: &HashMap<String, Value>) -> Expr {
    match e {
        Expr::Window { .. } => match map.get(&expr_text(e)) {
            Some(v) => Expr::Lit(v.clone()),
            None => e.clone(),
        },
        Expr::Bin(l, op, r) => Expr::Bin(
            Box::new(substitute_windows(l, map)),
            *op,
            Box::new(substitute_windows(r, map)),
        ),
        Expr::Not(x) => Expr::Not(Box::new(substitute_windows(x, map))),
        Expr::Neg(x) => Expr::Neg(Box::new(substitute_windows(x, map))),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(substitute_windows(x, map)), *n),
        Expr::Like(a, b, n) => Expr::Like(
            Box::new(substitute_windows(a, map)),
            Box::new(substitute_windows(b, map)),
            *n,
        ),
        Expr::In(a, list, n) => Expr::In(
            Box::new(substitute_windows(a, map)),
            list.iter().map(|x| substitute_windows(x, map)).collect(),
            *n,
        ),
        Expr::Between(a, b, c, n) => Expr::Between(
            Box::new(substitute_windows(a, map)),
            Box::new(substitute_windows(b, map)),
            Box::new(substitute_windows(c, map)),
            *n,
        ),
        Expr::Func(name, args) => Expr::Func(
            name.clone(),
            args.iter().map(|a| substitute_windows(a, map)).collect(),
        ),
        Expr::Case {
            operand,
            whens,
            default,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(substitute_windows(o, map))),
            whens: whens
                .iter()
                .map(|(c, v)| (substitute_windows(c, map), substitute_windows(v, map)))
                .collect(),
            default: default
                .as_ref()
                .map(|d| Box::new(substitute_windows(d, map))),
        },
        Expr::Cast(x, ty) => Expr::Cast(Box::new(substitute_windows(x, map)), *ty),
        Expr::InSubquery { lhs, sub, negated } => Expr::InSubquery {
            lhs: Box::new(substitute_windows(lhs, map)),
            sub: sub.clone(),
            negated: *negated,
        },
        other => other.clone(),
    }
}

pub(crate) fn eval_with_windows(
    access: &mut dyn TableAccess,
    e: &Expr,
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
    wins: Option<&HashMap<String, Value>>,
) -> SqlResult<Value> {
    if let Some(map) = wins {
        if expr_contains_window(e) {
            let rewritten = substitute_windows(e, map);
            return eval_expr(access, &rewritten, cols, row, session);
        }
    }
    eval_expr(access, e, cols, row, session)
}

pub(crate) fn window_frame_bounds(
    frame: Option<&WindowFrame>,
    order_by: &[(Expr, bool)],
    okv: &[(usize, Vec<Value>)],
    pos: usize,
    peer_start: &[usize],
    peer_end: &[usize],
) -> (isize, isize) {
    use FrameBound::*;
    let len = okv.len();
    if len == 0 {
        return (0, -1);
    }
    let effective: WindowFrame = match frame {
        Some(f) => f.clone(),
        None => {
            if order_by.is_empty() {
                WindowFrame {
                    units: WindowUnits::Range,
                    start: UnboundedPreceding,
                    end: UnboundedFollowing,
                }
            } else {
                WindowFrame {
                    units: WindowUnits::Range,
                    start: UnboundedPreceding,
                    end: CurrentRow,
                }
            }
        }
    };
    let len_i = len as isize;
    let pos_i = pos as isize;
    let bound_pos = |b: &FrameBound, is_start: bool| -> isize {
        match b {
            UnboundedPreceding => 0,
            UnboundedFollowing => len_i - 1,
            CurrentRow => {
                if effective.units == WindowUnits::Rows {
                    pos_i
                } else if is_start {
                    peer_start[pos] as isize
                } else {
                    peer_end[pos] as isize
                }
            }
            Preceding(_) | Following(_) => {
                if effective.units == WindowUnits::Rows {
                    let off = match b {
                        Preceding(n) => -(*n as isize),
                        Following(n) => *n as isize,
                        _ => 0,
                    };
                    pos_i + off
                } else if order_by.len() != 1 || okv[pos].1.is_empty() {
                    if is_start {
                        peer_start[pos] as isize
                    } else {
                        peer_end[pos] as isize
                    }
                } else if let Some(cur) = okv[pos].1[0].as_f64() {
                    let n = match b {
                        Preceding(n) => *n as f64,
                        Following(n) => *n as f64,
                        _ => 0.0,
                    };
                    let asc = order_by[0].1;
                    let delta = match b {
                        Preceding(_) => -n,
                        Following(_) => n,
                        _ => 0.0,
                    };
                    let target = if asc { cur + delta } else { cur - delta };
                    if is_start {
                        let mut p = 0usize;
                        while p < len {
                            let k = okv[p].1[0].as_f64().unwrap_or(f64::NAN);
                            let ok = if asc { k >= target } else { k <= target };
                            if ok {
                                break;
                            }
                            p += 1;
                        }
                        p as isize
                    } else {
                        let mut p = len as isize - 1;
                        while p >= 0 {
                            let k = okv[p as usize].1[0].as_f64().unwrap_or(f64::NAN);
                            let ok = if asc { k <= target } else { k >= target };
                            if ok {
                                break;
                            }
                            p -= 1;
                        }
                        p
                    }
                } else if is_start {
                    peer_start[pos] as isize
                } else {
                    peer_end[pos] as isize
                }
            }
        }
    };
    let lo_raw = bound_pos(&effective.start, true);
    let hi_raw = bound_pos(&effective.end, false);
    if hi_raw < 0 || lo_raw >= len_i || lo_raw > hi_raw {
        return (0, -1);
    }
    (lo_raw.max(0), hi_raw.min(len_i - 1))
}

pub(crate) fn window_agg_arg<'a>(fname: &str, args: &'a [Expr]) -> SqlResult<(bool, &'a Expr)> {
    match args {
        [Expr::Func(f, inner)] if f == "__DISTINCT" => {
            if let Some(e) = inner.first() {
                Ok((true, e))
            } else {
                Err(MysqlError::new(
                    1305,
                    "42000",
                    format!("{}() expects one argument", fname),
                ))
            }
        }
        [e] => Ok((false, e)),
        [] => Err(MysqlError::new(
            1305,
            "42000",
            format!("{}() expects one argument", fname),
        )),
        _ => Err(MysqlError::new(
            1305,
            "42000",
            format!("{}() expects one argument", fname),
        )),
    }
}

pub(crate) fn compute_windows(
    access: &mut dyn TableAccess,
    windows: &[Expr],
    rows: &[StoredRow],
    cols: &[Column],
    session: &mut Session,
) -> SqlResult<Vec<HashMap<String, Value>>> {
    let conn_coll = connection_collation(session);
    compute_windows_with(windows, rows.len(), cols, &conn_coll, |e, ri| {
        eval_expr(access, e, cols, &rows[ri].values, session)
    })
}

pub(crate) fn compute_windows_with<F>(
    windows: &[Expr],
    nrows: usize,
    cols: &[Column],
    conn_coll: &str,
    mut eval: F,
) -> SqlResult<Vec<HashMap<String, Value>>>
where
    F: FnMut(&Expr, usize) -> SqlResult<Value>,
{
    use std::collections::HashSet;
    let mut maps: Vec<HashMap<String, Value>> =
        (0..nrows).map(|_| HashMap::new()).collect();
    for win_expr in windows {
        let Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } = win_expr
        else {
            continue;
        };
        let key_name = expr_text(win_expr);
        let (fname, fargs) = match &**func {
            Expr::Func(name, args) => (name.to_ascii_uppercase(), args.as_slice()),
            _ => {
                return Err(MysqlError::new(
                    1305,
                    "42000",
                    "window function expected",
                ))
            }
        };
        let order_colls: Vec<Option<String>> = order_by
            .iter()
            .map(|(e, _)| crate::engine::expr::collation_for_expr(e, cols, conn_coll))
            .collect::<SqlResult<Vec<_>>>()?;
        let mut index: HashMap<Vec<String>, usize> = HashMap::new();
        let mut partitions: Vec<Vec<usize>> = Vec::new();
        for ri in 0..nrows {
            let mut k = Vec::with_capacity(partition_by.len());
            for e in partition_by {
                let v = eval(e, ri)?;
                k.push(collation_dedup_key(&v, e, cols, conn_coll)?);
            }
            match index.get(&k) {
                Some(pi) => partitions[*pi].push(ri),
                None => {
                    index.insert(k, partitions.len());
                    partitions.push(vec![ri]);
                }
            }
        }
        for part in partitions {
            let mut okv: Vec<(usize, Vec<Value>)> = Vec::with_capacity(part.len());
            for &ri in &part {
                let mut kv = Vec::with_capacity(order_by.len());
                for (e, _) in order_by {
                    kv.push(eval(e, ri)?);
                }
                okv.push((ri, kv));
            }
            if !order_by.is_empty() {
                okv.sort_by(|(_, ka), (_, kb)| {
                    for (k, (_, asc)) in order_by.iter().enumerate() {
                        let o = cmp_for_sort_coll(
                            &ka[k],
                            &kb[k],
                            order_colls.get(k).and_then(|c| c.as_deref()),
                        );
                        if o != Ordering::Equal {
                            return if *asc { o } else { o.reverse() };
                        }
                    }
                    Ordering::Equal
                });
            }
            let len = okv.len();
            let mut rank = vec![0i64; len];
            let mut dense = vec![0i64; len];
            let mut peer_start = vec![0usize; len];
            let mut peer_end = vec![len.saturating_sub(1); len];
            let same_peer = |a: &[Value], b: &[Value]| -> bool {
                if order_by.is_empty() {
                    return true;
                }
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .enumerate()
                        .all(|(k, (x, y))| {
                            cmp_for_sort_coll(
                                x,
                                y,
                                order_colls.get(k).and_then(|c| c.as_deref()),
                            ) == Ordering::Equal
                        })
            };
            if len > 0 {
                let mut i = 0usize;
                let mut d = 0i64;
                while i < len {
                    let mut j = i;
                    while j + 1 < len && same_peer(&okv[i].1, &okv[j + 1].1) {
                        j += 1;
                    }
                    d += 1;
                    for p in i..=j {
                        rank[p] = (i + 1) as i64;
                        dense[p] = d;
                        peer_start[p] = i;
                        peer_end[p] = j;
                    }
                    i = j + 1;
                }
            }
            for pos in 0..len {
                let ri = okv[pos].0;
                let (lo, hi) = window_frame_bounds(
                    frame.as_ref(),
                    order_by,
                    &okv,
                    pos,
                    &peer_start,
                    &peer_end,
                );
                let val = match fname.as_str() {
                    "ROW_NUMBER" => Value::Int((pos + 1) as i64),
                    "RANK" => Value::Int(rank[pos]),
                    "DENSE_RANK" => Value::Int(dense[pos]),
                    "PERCENT_RANK" => {
                        if len <= 1 {
                            Value::Double(0.0)
                        } else {
                            Value::Double((rank[pos] - 1) as f64 / (len - 1) as f64)
                        }
                    }
                    "CUME_DIST" => {
                        if len == 0 {
                            Value::Double(0.0)
                        } else {
                            Value::Double((peer_end[pos] + 1) as f64 / len as f64)
                        }
                    }
                    "NTILE" => {
                        let n = if let Some(e) = fargs.first() {
                            match eval(e, ri)? {
                                Value::Int(i) if i > 0 => i as usize,
                                Value::Double(d) if d > 0.0 && d <= i64::MAX as f64 => d as usize,
                                Value::Decimal(d, s)
                                    if d > 0 && d <= i64::MAX as i128 * 10i128.pow(s as u32) =>
                                {
                                    (d / 10i128.pow(s as u32)) as usize
                                }
                                _ => {
                                    return Err(MysqlError::new(
                                        1210,
                                        "HY000",
                                        "Incorrect arguments to ntile",
                                    ));
                                }
                            }
                        } else {
                            return Err(MysqlError::new(
                                1210,
                                "HY000",
                                "Incorrect arguments to ntile",
                            ));
                        };
                        let base = len / n;
                        let rem = len % n;
                        let mut bucket = 1usize;
                        let mut cur = 0usize;
                        for b in 1..=n {
                            let size = base + if b <= rem { 1 } else { 0 };
                            if pos < cur + size {
                                bucket = b;
                                break;
                            }
                            cur += size;
                        }
                        Value::Int(bucket as i64)
                    }
                    "LEAD" | "LAG" => {
                        let offset = if fargs.len() >= 2 {
                            eval(&fargs[1], ri)?.as_i64().unwrap_or(1).max(0) as isize
                        } else {
                            1
                        };
                        let target = if fname == "LEAD" {
                            pos as isize + offset
                        } else {
                            pos as isize - offset
                        };
                        if target >= 0 && (target as usize) < len {
                            let tr = okv[target as usize].0;
                            eval(&fargs[0], tr)?
                        } else if fargs.len() >= 3 {
                            eval(&fargs[2], ri)?
                        } else {
                            Value::Null
                        }
                    }
                    "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE" => {
                        if lo > hi {
                            Value::Null
                        } else {
                            let target_pos: Option<usize> = if fname == "FIRST_VALUE" {
                                Some(lo as usize)
                            } else if fname == "LAST_VALUE" {
                                Some(hi as usize)
                            } else {
                                let n = if fargs.len() >= 2 {
                                    eval(&fargs[1], ri)?.as_i64().unwrap_or(1)
                                } else {
                                    1
                                };
                                if n >= 1 {
                                    let p = lo + (n - 1) as isize;
                                    if p <= hi {
                                        Some(p as usize)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            };
                            match target_pos {
                                Some(p) => {
                                    let tr = okv[p].0;
                                    eval(&fargs[0], tr)?
                                }
                                None => Value::Null,
                            }
                        }
                    }
                    "COUNT" => {
                        if matches!(fargs, [Expr::Star]) {
                            Value::Int(if lo > hi { 0 } else { (hi - lo + 1) as i64 })
                        } else if fargs.is_empty() {
                            return Err(MysqlError::new(
                                1305,
                                "42000",
                                "COUNT() expects one argument",
                            ));
                        } else {
                            let (distinct, e) = window_agg_arg(&fname, fargs)?;
                            let mut seen = HashSet::new();
                            let mut n = 0i64;
                            if lo <= hi {
                                for p in lo..=hi {
                                    let tr = okv[p as usize].0;
                                    let v = eval(e, tr)?;
                                    if !v.is_null()
                                        && (!distinct || seen.insert(dedup_key(&v)))
                                    {
                                        n += 1;
                                    }
                                }
                            }
                            Value::Int(n)
                        }
                    }
                    "BIT_AND" | "BIT_OR" | "BIT_XOR" => {
                        let (_, e) = window_agg_arg(&fname, fargs)?;
                        let mut acc: u64 = if fname == "BIT_AND" { u64::MAX } else { 0 };
                        let mut any = false;
                        if lo <= hi {
                            for p in lo..=hi {
                                let tr = okv[p as usize].0;
                                let v = eval(e, tr)?;
                                if v.is_null() {
                                    continue;
                                }
                                any = true;
                                let x = v.as_i64().unwrap_or(0) as u64;
                                match fname.as_str() {
                                    "BIT_AND" => acc &= x,
                                    "BIT_OR" => acc |= x,
                                    _ => acc ^= x,
                                }
                            }
                        }
                        if !any && fname != "BIT_AND" {
                            Value::Int(0)
                        } else {
                            Value::Int(acc as i64)
                        }
                    }
                    "STDDEV" | "STDDEV_POP" | "STDDEV_SAMP" | "VARIANCE" | "VAR_POP"
                    | "VAR_SAMP" => {
                        let (_, e) = window_agg_arg(&fname, fargs)?;
                        let mut vals = Vec::new();
                        if lo <= hi {
                            for p in lo..=hi {
                                let tr = okv[p as usize].0;
                                let v = eval(e, tr)?;
                                if let Some(f) = v.as_f64() {
                                    vals.push(f);
                                }
                            }
                        }
                        if vals.is_empty() {
                            Value::Null
                        } else {
                            let n = vals.len() as f64;
                            let mean = vals.iter().sum::<f64>() / n;
                            let sq: f64 = vals.iter().map(|x| (x - mean) * (x - mean)).sum();
                            let sample = matches!(fname.as_str(), "STDDEV_SAMP" | "VAR_SAMP" | "STDDEV");
                            if sample && vals.len() < 2 {
                                Value::Null
                            } else {
                                let var = if sample { sq / (n - 1.0) } else { sq / n };
                                if fname.contains("STDDEV") {
                                    Value::Double(var.sqrt())
                                } else {
                                    Value::Double(var)
                                }
                            }
                        }
                    }
                    "SUM" | "AVG" | "MIN" | "MAX" => {
                        let (distinct, e) = window_agg_arg(&fname, fargs)?;
                        let mut values: Vec<Value> = Vec::new();
                        let mut seen = HashSet::new();
                        if lo <= hi {
                            for p in lo..=hi {
                                let tr = okv[p as usize].0;
                                let v = eval(e, tr)?;
                                if v.is_null() {
                                    continue;
                                }
                                if distinct && !seen.insert(dedup_key(&v)) {
                                    continue;
                                }
                                values.push(v);
                            }
                        }
                        if values.is_empty() {
                            Value::Null
                        } else {
                            match fname.as_str() {
                                "MIN" => values
                                    .into_iter()
                                    .reduce(|a, b| {
                                        if cmp_values(&a, &b) == Some(Ordering::Greater) {
                                            b
                                        } else {
                                            a
                                        }
                                    })
                                    .unwrap_or(Value::Null),
                                "MAX" => values
                                    .into_iter()
                                    .reduce(|a, b| {
                                        if cmp_values(&a, &b) == Some(Ordering::Less) {
                                            b
                                        } else {
                                            a
                                        }
                                    })
                                    .unwrap_or(Value::Null),
                                "SUM" => {
                                    if values.iter().all(|v| matches!(v, Value::Int(_))) {
                                        let sum: i64 = values.iter().filter_map(|v| v.as_i64()).sum();
                                        Value::Int(sum)
                                    } else {
                                        let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
                                        Value::Double(sum)
                                    }
                                }
                                _ => {
                                    let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
                                    Value::Double(sum / values.len() as f64)
                                }
                            }
                        }
                    }
                    "JSON_ARRAYAGG" => {
                        let (_, e) = window_agg_arg(&fname, fargs)?;
                        let mut parts: Vec<String> = Vec::new();
                        if lo <= hi {
                            for p in lo..=hi {
                                let tr = okv[p as usize].0;
                                let v = eval(e, tr)?;
                                if v.is_null() {
                                    continue;
                                }
                                let jv = json_value_from_operand(&v);
                                parts.push(serde_json::to_string(&jv).unwrap_or_default());
                            }
                        }
                        Value::Str(format!("[{}]", parts.join(", ")))
                    }
                    other => {
                        return Err(MysqlError::new(
                            1305,
                            "42000",
                            format!("FUNCTION {} does not exist in yasql", other),
                        ))
                    }
                };
                maps[ri].insert(key_name.clone(), val);
            }
        }
    }
    Ok(maps)
}
