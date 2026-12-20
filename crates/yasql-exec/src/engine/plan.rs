use super::*;

/// How a single-table read is executed.
#[derive(Debug, Clone)]
pub(crate) enum Plan {
    /// Full unique-index equality lookup.
    Const {
        label: String,
        index_cols: Vec<usize>,
        values: Vec<Value>,
    },
    /// Equality lookup on a leading prefix of an index (`type=ref`).
    Ref {
        label: String,
        index_cols: Vec<usize>,
        values: Vec<Value>,
    },
    /// Equality prefix + range (or range on the first column).
    Range {
        label: String,
        index_cols: Vec<usize>,
        eq_values: Vec<Value>,
        lo: Option<(Value, bool)>,
        hi: Option<(Value, bool)>,
        use_secondary: bool,
    },
    /// Full/ordered scan over one index without an equality/range bound.
    IndexOrder {
        label: String,
        index_cols: Vec<usize>,
        desc: bool,
    },
    /// Full table scan.
    Scan,
}

pub(crate) struct PredCond {
    pub(crate) col: usize,
    pub(crate) op: BinOp,
    pub(crate) value: Value,
}

pub(crate) fn flip_op(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        other => other,
    }
}

pub(crate) fn collect_predconds(schema: &TableSchema, e: &Expr, out: &mut Vec<PredCond>) {
    match e {
        Expr::Bin(l, BinOp::And, r) => {
            collect_predconds(schema, l, out);
            collect_predconds(schema, r, out);
        }
        Expr::Between(col, lo, hi, false) => {
            if let (Expr::Col(colname), Expr::Lit(lo_v), Expr::Lit(hi_v)) =
                (&**col, &**lo, &**hi)
            {
                if lo_v.is_null() || hi_v.is_null() {
                    return;
                }
                let idx = find_column(&schema.columns, colname)
                    .or_else(|| find_column(&schema.columns, split_table(colname).1));
                let Some(idx) = idx else {
                    return;
                };
                if let (Ok(lv), Ok(hv)) = (
                    coerce_value(lo_v.clone(), &schema.columns[idx]),
                    coerce_value(hi_v.clone(), &schema.columns[idx]),
                ) {
                    out.push(PredCond {
                        col: idx,
                        op: BinOp::Ge,
                        value: lv,
                    });
                    out.push(PredCond {
                        col: idx,
                        op: BinOp::Le,
                        value: hv,
                    });
                }
            }
        }
        Expr::Bin(l, op @ (BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), r) => {
            let (colname, flipped, raw) = match (&**l, &**r) {
                (Expr::Col(c), Expr::Lit(v)) => (c.clone(), false, v.clone()),
                (Expr::Lit(v), Expr::Col(c)) => (c.clone(), true, v.clone()),
                _ => return,
            };
            if raw.is_null() {
                return;
            }
            let idx = find_column(&schema.columns, &colname)
                .or_else(|| find_column(&schema.columns, split_table(&colname).1));
            let Some(idx) = idx else {
                return;
            };
            let value = match coerce_value(raw, &schema.columns[idx]) {
                Ok(v) => v,
                Err(_) => return,
            };
            let op = if flipped { flip_op(*op) } else { *op };
            out.push(PredCond { col: idx, op, value });
        }
        _ => {}
    }
}

pub(crate) fn plan_index_cols(plan: &Plan) -> Option<(&str, &[usize])> {
    match plan {
        Plan::Const { label, index_cols, .. }
        | Plan::Ref { label, index_cols, .. }
        | Plan::Range { label, index_cols, .. }
        | Plan::IndexOrder { label, index_cols, .. } => Some((label.as_str(), index_cols.as_slice())),
        Plan::Scan => None,
    }
}

pub(crate) fn plan_for(schema: &TableSchema, filter: &Option<Expr>, rows_est: u64) -> Plan {
    let Some(f) = filter else {
        return Plan::Scan;
    };
    let mut preds = Vec::new();
    collect_predconds(schema, f, &mut preds);
    if preds.is_empty() {
        return Plan::Scan;
    }
    let mut candidates: Vec<(String, Vec<usize>, bool, bool)> = schema
        .constraint_groups()
        .into_iter()
        .map(|(name, cols)| {
            let sec = cols.len() > 1;
            (name, cols, true, sec)
        })
        .collect();
    for idx in &schema.indexes {
        if idx.prefixes.iter().any(|p| p.is_some()) {
            continue;
        }
        candidates.push((idx.name.clone(), idx.columns.clone(), idx.unique, true));
    }
    let total = rows_est.max(1) as f64;
    let mut best: Option<(f64, i64, Plan)> = None;
    for (label, cols, unique, use_secondary) in candidates {
        if cols.is_empty() {
            continue;
        }
        let mut eq_values: Vec<Value> = Vec::new();
        let mut lo: Option<(Value, bool)> = None;
        let mut hi: Option<(Value, bool)> = None;
        let mut used_range = false;
        let mut matched = 0usize;
        for col in &cols {
            if let Some(p) = preds
                .iter()
                .find(|p| p.col == *col && p.op == BinOp::Eq)
            {
                eq_values.push(p.value.clone());
                matched += 1;
                continue;
            }
            let mut has_range = false;
            for p in preds.iter().filter(|p| p.col == *col) {
                match p.op {
                    BinOp::Gt => {
                        lo = Some((p.value.clone(), false));
                        has_range = true;
                    }
                    BinOp::Ge => {
                        lo = Some((p.value.clone(), true));
                        has_range = true;
                    }
                    BinOp::Lt => {
                        hi = Some((p.value.clone(), false));
                        has_range = true;
                    }
                    BinOp::Le => {
                        hi = Some((p.value.clone(), true));
                        has_range = true;
                    }
                    _ => {}
                }
            }
            if has_range {
                used_range = true;
                matched += 1;
            }
            break;
        }
        if matched == 0 {
            continue;
        }
        let plan = if eq_values.len() == cols.len() && unique {
            Plan::Const {
                label: label.clone(),
                index_cols: cols.clone(),
                values: eq_values,
            }
        } else if used_range || (lo.is_some() || hi.is_some()) {
            Plan::Range {
                label: label.clone(),
                index_cols: cols.clone(),
                eq_values,
                lo,
                hi,
                use_secondary,
            }
        } else {
            Plan::Ref {
                label: label.clone(),
                index_cols: cols.clone(),
                values: eq_values,
            }
        };
        // Basic selectivity/cost model: equality narrows by ~10x per prefix
        // column, ranges by ~4x; unique/primary equality is 1 row. Index
        // overhead is modelled by the small additive term.
        let eq_len = match &plan {
            Plan::Ref { values, .. } => values.len(),
            Plan::Range { eq_values, .. } => eq_values.len(),
            _ => 0,
        };
        let is_const = matches!(plan, Plan::Const { .. });
        let mut est_rows = if is_const { 1.0 } else { total };
        if !is_const {
            for _ in 0..eq_len {
                est_rows = (est_rows / 10.0).max(1.0);
            }
            if matches!(plan, Plan::Range { .. }) {
                est_rows = (est_rows / 4.0).max(1.0);
            }
        }
        let cost = est_rows * 10.0 + 1.0 + if matches!(plan, Plan::Range { .. }) { 2.0 } else { 0.0 };
        let score = if is_const { 1000 } else { 0 }
            + matched as i64 * 10
            + if matches!(plan, Plan::Range { .. }) { 5 } else { 0 }
            + if unique { 2 } else { 0 };
        let better = match &best {
            None => true,
            Some((bc, bs, _)) => cost < *bc - 1e-9 || ((cost - *bc).abs() < 1e-9 && score > *bs),
        };
        if better {
            best = Some((cost, score, plan));
        }
    }
    best.map(|(_, _, p)| p).unwrap_or(Plan::Scan)
}

pub(crate) fn order_col_indices(schema: &TableSchema, order: &[(String, bool)]) -> Option<Vec<usize>> {
    let mut out = Vec::with_capacity(order.len());
    for (name, _) in order {
        if name.parse::<usize>().is_ok() {
            return None;
        }
        let idx = find_column(&schema.columns, name)
            .or_else(|| find_column(&schema.columns, split_table(name).1))?;
        out.push(idx);
    }
    Some(out)
}

pub(crate) fn order_direction(order: &[(String, bool)]) -> Option<bool> {
    if order.is_empty() {
        return None;
    }
    let desc = !order[0].1;
    if order.iter().all(|(_, asc)| !*asc == desc) {
        Some(desc)
    } else {
        None
    }
}

pub(crate) fn order_matches_index(schema: &TableSchema, order: &[(String, bool)], index_cols: &[usize]) -> Option<bool> {
    if order.is_empty() {
        return None;
    }
    let desc = order_direction(order)?;
    let ocols = order_col_indices(schema, order)?;
    if ocols.len() > index_cols.len() {
        return None;
    }
    if ocols.iter().zip(index_cols.iter()).all(|(a, b)| a == b) {
        Some(desc)
    } else {
        None
    }
}

pub(crate) fn order_index_for(schema: &TableSchema, order: &[(String, bool)]) -> Option<(String, Vec<usize>, bool)> {
    let desc = order_direction(order)?;
    let ocols = order_col_indices(schema, order)?;
    if ocols.is_empty() {
        return None;
    }
    let mut candidates: Vec<(String, Vec<usize>)> = schema.constraint_groups();
    for idx in &schema.indexes {
        if idx.prefixes.iter().any(|p| p.is_some()) {
            continue;
        }
        candidates.push((idx.name.clone(), idx.columns.clone()));
    }
    // Prefer the shortest index whose leading prefix matches ORDER BY.
    candidates.sort_by_key(|(_, cols)| cols.len());
    for (label, cols) in candidates {
        if cols.len() >= ocols.len()
            && ocols.iter().zip(cols.iter()).all(|(a, b)| a == b)
        {
            return Some((label, cols, desc));
        }
    }
    None
}

pub(crate) fn split_conjuncts(e: &Expr, out: &mut Vec<Expr>) {
    if let Expr::Bin(l, BinOp::And, r) = e {
        split_conjuncts(l, out);
        split_conjuncts(r, out);
    } else {
        out.push(e.clone());
    }
}

pub(crate) fn and_exprs(mut list: Vec<Expr>) -> Option<Expr> {
    if list.is_empty() {
        return None;
    }
    let mut out = list.remove(0);
    for e in list {
        out = Expr::Bin(Box::new(out), BinOp::And, Box::new(e));
    }
    Some(out)
}

/// Collect column indices referenced by an expression; `None` when the
/// expression cannot be resolved in `cols` (subqueries/windows/unknown).
pub(crate) fn expr_col_indices_schema(e: &Expr, schema: &TableSchema) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    fn walk(e: &Expr, schema: &TableSchema, out: &mut Vec<usize>) -> Option<()> {
        match e {
            Expr::Col(name) => {
                let idx = find_column(&schema.columns, name)
                    .or_else(|| find_column(&schema.columns, split_table(name).1))?;
                out.push(idx);
                Some(())
            }
            Expr::Lit(_) | Expr::Param(_) | Expr::UserVar(_) | Expr::Default => Some(()),
            Expr::Row(_) => None,
            Expr::Star | Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Window { .. } => None,
            Expr::Func(_, args) => {
                for a in args {
                    walk(a, schema, out)?;
                }
                Some(())
            }
            Expr::Bin(l, _, r) => {
                walk(l, schema, out)?;
                walk(r, schema, out)
            }
            Expr::Not(x) | Expr::Neg(x) | Expr::Cast(x, _) => walk(x, schema, out),
            Expr::IsNull(x, _) => walk(x, schema, out),
            Expr::Like(a, b, _) => {
                walk(a, schema, out)?;
                walk(b, schema, out)
            }
            Expr::In(a, list, _) => {
                walk(a, schema, out)?;
                for x in list {
                    walk(x, schema, out)?;
                }
                Some(())
            }
            Expr::Between(a, b, c, _) => {
                walk(a, schema, out)?;
                walk(b, schema, out)?;
                walk(c, schema, out)
            }
            Expr::Case { operand, whens, default } => {
                if let Some(o) = operand {
                    walk(o, schema, out)?;
                }
                for (c, v) in whens {
                    walk(c, schema, out)?;
                    walk(v, schema, out)?;
                }
                if let Some(d) = default {
                    walk(d, schema, out)?;
                }
                Some(())
            }
        }
    }
    walk(e, schema, &mut out)?;
    Some(out)
}

pub(crate) fn conjunct_consumed(plan: &Plan, schema: &TableSchema, c: &Expr) -> bool {
    let (label_cols, eq_len, eq_vals, lo, hi) = match plan {
        Plan::Const { index_cols, values, .. } => {
            (index_cols.as_slice(), values.len(), Some(values.as_slice()), &None, &None)
        }
        Plan::Ref { index_cols, values, .. } => (index_cols.as_slice(), values.len(), Some(values.as_slice()), &None, &None),
        Plan::Range { index_cols, eq_values, lo, hi, .. } => {
            (index_cols.as_slice(), eq_values.len(), Some(eq_values.as_slice()), lo, hi)
        }
        Plan::IndexOrder { .. } | Plan::Scan => return false,
    };
    let simple = |c: &Expr| -> Option<(usize, BinOp, Value)> {
        match c {
            Expr::Bin(l, op @ (BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), r) => {
                let (name, flipped, raw) = match (&**l, &**r) {
                    (Expr::Col(n), Expr::Lit(v)) => (n, false, v),
                    (Expr::Lit(v), Expr::Col(n)) => (n, true, v),
                    _ => return None,
                };
                let idx = find_column(&schema.columns, name)
                    .or_else(|| find_column(&schema.columns, split_table(name).1))?;
                let v = coerce_value(raw.clone(), &schema.columns[idx]).ok()?;
                Some((idx, if flipped { flip_op(*op) } else { *op }, v))
            }
            _ => None,
        }
    };
    if let Some((col, op, val)) = simple(c) {
        let Some(pos) = label_cols.iter().position(|x| *x == col) else { return false; };
        if pos < eq_len {
            if op == BinOp::Eq {
                return eq_vals.and_then(|vs| vs.get(pos)).is_some_and(|v| cmp_values(v, &val) == Some(Ordering::Equal));
            }
            return false;
        }
        if pos == eq_len {
            match op {
                BinOp::Ge => return lo.as_ref().is_some_and(|(v, inc)| *inc && cmp_values(v, &val) == Some(Ordering::Equal)),
                BinOp::Gt => return lo.as_ref().is_some_and(|(v, inc)| !*inc && cmp_values(v, &val) == Some(Ordering::Equal)),
                BinOp::Le => return hi.as_ref().is_some_and(|(v, inc)| *inc && cmp_values(v, &val) == Some(Ordering::Equal)),
                BinOp::Lt => return hi.as_ref().is_some_and(|(v, inc)| !*inc && cmp_values(v, &val) == Some(Ordering::Equal)),
                _ => return false,
            }
        }
    }
    if let Expr::Between(x, l, h, false) = c {
        if let (Expr::Col(name), Expr::Lit(lv), Expr::Lit(hv)) = (&**x, &**l, &**h) {
            if let Some(idx) = find_column(&schema.columns, name)
                .or_else(|| find_column(&schema.columns, split_table(name).1))
            {
                let Some(pos) = label_cols.iter().position(|p| *p == idx) else { return false; };
                if pos == eq_len {
                    let Ok(lv) = coerce_value(lv.clone(), &schema.columns[idx]) else { return false; };
                    let Ok(hv) = coerce_value(hv.clone(), &schema.columns[idx]) else { return false; };
                    let lo_ok = lo.as_ref().is_some_and(|(v, inc)| *inc && cmp_values(v, &lv) == Some(Ordering::Equal));
                    let hi_ok = hi.as_ref().is_some_and(|(v, inc)| *inc && cmp_values(v, &hv) == Some(Ordering::Equal));
                    return lo_ok && hi_ok;
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PlanMeta {
    pub(crate) pushed: Option<Expr>,
    pub(crate) post: Option<Expr>,
    pub(crate) icp: bool,
    pub(crate) using_index: bool,
    pub(crate) using_where: bool,
    pub(crate) ordered: bool,
    pub(crate) order_desc: Option<bool>,
}

pub(crate) fn expr_cols_subset(e: &Expr, schema: &TableSchema, idx_set: &HashSet<usize>) -> bool {
    expr_col_indices_schema(e, schema)
        .map(|cols| cols.iter().all(|i| idx_set.contains(i)))
        .unwrap_or(false)
}

pub(crate) fn plan_meta(
    plan: &Plan,
    schema: &TableSchema,
    sel: &SelectStmt,
    filter: &Option<Expr>,
    _rows_est: u64,
) -> PlanMeta {
    let mut meta = PlanMeta::default();
    let Some((_, index_cols)) = plan_index_cols(plan) else {
        meta.using_where = filter.is_some();
        return meta;
    };
    let idx_set: HashSet<usize> = index_cols.iter().copied().collect();
    let mut pushed = Vec::new();
    let mut post = Vec::new();
    if let Some(f) = filter {
        let mut conjs = Vec::new();
        split_conjuncts(f, &mut conjs);
        for c in conjs {
            if conjunct_consumed(plan, schema, &c) {
                continue;
            }
            if expr_cols_subset(&c, schema, &idx_set) {
                pushed.push(c);
            } else {
                post.push(c);
            }
        }
    }
    meta.pushed = and_exprs(pushed);
    meta.post = and_exprs(post);
    meta.icp = meta.pushed.is_some();
    meta.using_where = meta.post.is_some();
    meta.order_desc = if sel.order.is_empty() {
        None
    } else {
        order_matches_index(schema, &sel.order, index_cols)
    };
    meta.ordered = meta.order_desc.is_some() || matches!(plan, Plan::IndexOrder { .. });
    let mut covering = sel.joins.is_empty()
        && sel.lock.is_none()
        && meta.post.is_none()
        && sel.into.is_none();
    if covering {
        for item in &sel.items {
            match item {
                SelectItem::Star => {
                    if !schema
                        .columns
                        .iter()
                        .enumerate()
                        .all(|(i, _)| idx_set.contains(&i))
                    {
                        covering = false;
                        break;
                    }
                }
                SelectItem::StarOf(_) => {
                    covering = false;
                    break;
                }
                SelectItem::Col(name) => {
                    if !expr_cols_subset(&Expr::Col(name.clone()), schema, &idx_set) {
                        covering = false;
                        break;
                    }
                }
                SelectItem::Expr(e, _) => {
                    if !expr_cols_subset(e, schema, &idx_set) {
                        covering = false;
                        break;
                    }
                }
            }
        }
    }
    if covering {
        for g in &sel.group_by {
            if !expr_cols_subset(g, schema, &idx_set) {
                covering = false;
                break;
            }
        }
    }
    if covering {
        if let Some(h) = &sel.having {
            if !expr_cols_subset(h, schema, &idx_set) {
                covering = false;
            }
        }
    }
    if covering {
        if let Some(f) = filter {
            if !expr_cols_subset(f, schema, &idx_set) {
                covering = false;
            }
        }
    }
    if covering {
        for (name, _) in &sel.order {
            if name.parse::<usize>().is_ok()
                || !expr_cols_subset(&Expr::Col(name.clone()), schema, &idx_set)
            {
                covering = false;
                break;
            }
        }
    }
    if covering && !sel.order.is_empty() && !meta.ordered && !matches!(plan, Plan::Const { .. }) {
        covering = false;
    }
    meta.using_index = covering;
    meta
}

pub(crate) fn plan_extra(meta: &PlanMeta, scan_filter: bool) -> String {
    let mut parts = Vec::new();
    if meta.icp {
        parts.push("Using index condition".to_string());
    }
    if meta.using_where || (scan_filter && !meta.icp) {
        parts.push("Using where".to_string());
    }
    if meta.ordered && meta.order_desc.is_some() {
        parts.push("Using index for order by".to_string());
    }
    if meta.using_index {
        parts.push("Using index".to_string());
    }
    parts.join("; ")
}

/// Recognise `col = literal` on a unique/primary key column.
pub(crate) fn indexed_equality(schema: &TableSchema, filter: &Option<Expr>) -> Option<(String, usize, Value)> {
    let (col, value) = match filter {
        Some(Expr::Bin(l, BinOp::Eq, r)) => match (&**l, &**r) {
            (Expr::Col(c), Expr::Lit(v)) => (c.clone(), v.clone()),
            (Expr::Lit(v), Expr::Col(c)) => (c.clone(), v.clone()),
            _ => return None,
        },
        _ => return None,
    };
    if value.is_null() {
        return None;
    }
    let idx = find_column(&schema.columns, &col)?;
    let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
    let label = if pk_count == 1 && schema.columns[idx].primary_key {
        "PRIMARY".to_string()
    } else {
        schema
            .unique_groups()
            .into_iter()
            .find(|(_, group)| group.len() == 1 && group[0] == idx)
            .map(|(label, _)| label)?
    };
    Some((label, idx, value))
}

pub(crate) fn explain_dummy_sel() -> SelectStmt {
    SelectStmt {
        ctes: Vec::new(),
        set_ops: Vec::new(),
        left_branch: None,
        items: vec![SelectItem::Star],
        distinct: false,
        calc_found_rows: false,
        table: None,
        derived: None,
        values: None,
        table_alias: None,
                table_alias_cols: Vec::new(),
        joins: Vec::new(),
        filter: None,
        order: Vec::new(),
        limit: None,
        offset: 0,
        limit_param: None,
        offset_param: None,
        group_by: Vec::new(),
        having: None,
        into: None,
        lock: Some(SelectLock::Share),
    }
}

pub(crate) fn explain_cols_for(schema: &TableSchema, qualifier: &str) -> Vec<Column> {
    schema
        .columns
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.qualifier = (qualifier.to_string()).into();
            c
        })
        .collect()
}

pub(crate) fn explain_est_rows(plan: &Plan, rows_est: u64) -> i64 {
    let total = rows_est.max(1) as f64;
    match plan {
        Plan::Const { .. } => 1,
        Plan::Ref { values, .. } => {
            let mut est = total;
            for _ in 0..values.len() {
                est = (est / 10.0).max(1.0);
            }
            est.round() as i64
        }
        Plan::Range { eq_values, .. } => {
            let mut est = total;
            for _ in 0..eq_values.len() {
                est = (est / 10.0).max(1.0);
            }
            est = (est / 4.0).max(1.0);
            est.round() as i64
        }
        Plan::IndexOrder { .. } | Plan::Scan => rows_est as i64,
    }
}

pub(crate) fn explain_outcome(
    storage: &dyn Storage,
    session: &Session,
    rest: &str,
) -> SqlResult<Outcome> {
    let access = StoreAccess {
        storage,
        db: session.db_name().to_string(),
    };
    let stmt = parser::parse(rest)?;
    let columns = vec![
        Column::new("id", DataType::Int),
        Column::new("select_type", DataType::VarChar(32)),
        Column::new("table", DataType::VarChar(64)),
        Column::new("type", DataType::VarChar(16)),
        Column::new("possible_keys", DataType::VarChar(64)),
        Column::new("key", DataType::VarChar(64)),
        Column::new("rows", DataType::BigInt),
        Column::new("Extra", DataType::VarChar(128)),
    ];

    let sel_opt = match &stmt {
        Stmt::Select(sel) if !sel.set_ops.is_empty() || sel.left_branch.is_some() => {
            return Err(MysqlError::new(
                1235,
                "42000",
                "EXPLAIN for compound queries is not supported by yasql",
            ));
        }
        Stmt::Select(sel) => Some(sel),
        _ => None,
    };
    let Some(sel) = sel_opt else {
        let mut row = vec![
            Value::Int(1),
            Value::Str("SIMPLE".to_string()),
            Value::Null,
            Value::Str(String::new()),
            Value::Null,
            Value::Null,
            Value::Int(1),
            Value::Str("No tables used".to_string()),
        ];
        row.truncate(8);
        return Ok(Outcome::Rows {
            columns,
            rows: vec![row],
        });
    };

    // JOIN EXPLAIN: emit one row per participating table with the chosen
    // access path (base/filter index or inner-table join index lookup).
    if !sel.joins.is_empty() {
        // WHERE predicates may be pre-pushed into single-table access paths
        // only for all-INNER joins; outer joins must keep null-extended rows
        // until the final WHERE filter (IS NULL anti-joins etc.).
        let all_inner = sel.joins.iter().all(|j| j.kind == JoinKind::Inner);
        let base = sel
            .table
            .clone()
            .ok_or_else(|| MysqlError::new(1064, "42000", "missing FROM"))?;
        let (_, base_logical) = split_table(&base);
        let base_qualifier = sel
            .table_alias
            .clone()
            .unwrap_or_else(|| base_logical.to_string());
        let base_schema = access.schema(&base).ok_or_else(|| {
            MysqlError::new(
                1146,
                "42S02",
                format!("Table 'yasql.{}' doesn't exist", base_logical),
            )
        })?;
        let base_cols = explain_cols_for(&base_schema, &base_qualifier);
        let base_where = if all_inner {
            conjuncts_matching_cols(&sel.filter, &base_cols)
        } else {
            None
        };
        let base_est = access.table_row_count(&base);
        let base_plan = plan_for(&base_schema, &base_where, base_est);
        let base_meta = plan_meta(
            &base_plan,
            &base_schema,
            &explain_dummy_sel(),
            &base_where,
            base_est,
        );
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut push_row = |table: &str, plan: &Plan, meta: &PlanMeta, est: u64| {
            let (ty, key, est_rows) = match plan {
                Plan::Const { label, .. } => ("const", Some(label.clone()), 1),
                Plan::Ref { label, .. } => ("ref", Some(label.clone()), explain_est_rows(plan, est)),
                Plan::Range { label, .. } => ("range", Some(label.clone()), explain_est_rows(plan, est)),
                Plan::IndexOrder { label, .. } => ("index", Some(label.clone()), est as i64),
                Plan::Scan => ("ALL", None, est as i64),
            };
            let extra = plan_extra(meta, matches!(plan, Plan::Scan) && meta.using_where);
            rows.push(vec![
                Value::Int(1),
                Value::Str("SIMPLE".to_string()),
                Value::Str(table.to_string()),
                Value::Str(ty.to_string()),
                key.as_ref().map(|k| Value::Str(k.clone())).unwrap_or(Value::Null),
                key.as_ref().map(|k| Value::Str(k.clone())).unwrap_or(Value::Null),
                Value::Int(est_rows),
                Value::Str(extra),
            ]);
        };
        push_row(&base_qualifier, &base_plan, &base_meta, base_est);

        let mut left_cols = base_cols;
        for join in &sel.joins {
            let (_, logical) = split_table(&join.table);
            let qualifier = join.alias.clone().unwrap_or_else(|| logical.to_string());
            let right_schema = access.schema(&join.table);
            let Some(rschema) = right_schema else {
                rows.push(vec![
                    Value::Int(1),
                    Value::Str("SIMPLE".to_string()),
                    Value::Str(qualifier.clone()),
                    Value::Str("ALL".to_string()),
                    Value::Null,
                    Value::Null,
                    Value::Int(0),
                    Value::Str("Using where".to_string()),
                ]);
                continue;
            };
            let right_cols = explain_cols_for(&rschema, &qualifier);
            let right_where = if all_inner {
                conjuncts_matching_cols(&sel.filter, &right_cols)
            } else {
                None
            };
            let est = access.table_row_count(&join.table);
            let mut rplan = plan_for(&rschema, &right_where, est);
            let mut meta = plan_meta(&rplan, &rschema, &explain_dummy_sel(), &right_where, est);
            let mut join_label: Option<String> = None;
            let mut join_unique = false;
            if matches!(rplan, Plan::Scan) && join.kind != JoinKind::Right {
                // Compute USING/NATURAL/ON equality pairs against accumulated left cols.
                let mut eq_pairs: Vec<(usize, usize)> = Vec::new();
                if join.natural || join.using.is_some() {
                    let names: Vec<String> = if let Some(u) = &join.using {
                        u.clone()
                    } else {
                        right_cols
                            .iter()
                            .filter(|c| left_cols.iter().any(|lc| lc.name.eq_ignore_ascii_case(&c.name)))
                            .map(|c| c.name.to_string())
                            .collect()
                    };
                    for name in names {
                        let li = left_cols.iter().position(|c| c.name.eq_ignore_ascii_case(&name));
                        let ri = right_cols.iter().position(|c| c.name.eq_ignore_ascii_case(&name));
                        if let (Some(li), Some(ri)) = (li, ri) {
                            eq_pairs.push((li, ri));
                        }
                    }
                } else if let Some(on) = &join.on {
                    eq_pairs = collect_join_eq_pairs(on, &left_cols, &right_cols);
                }
                for (_li, rj) in &eq_pairs {
                    if let Some((label, cols, uf)) = join_index_candidate(&rschema, *rj) {
                        _ = cols;
                        join_label = Some(label);
                        join_unique = uf;
                        break;
                    }
                }
            }
            if let Some(label) = join_label {
                let ty = if join_unique { "eq_ref" } else { "ref" };
                let est_rows = if join_unique {
                    1
                } else {
                    (est / 10).max(1) as i64
                };
                let mut extra = String::new();
                if meta.icp {
                    extra.push_str("Using index condition");
                }
                if meta.using_where || right_where.is_some() || join.on.is_some() {
                    if !extra.is_empty() {
                        extra.push_str("; ");
                    }
                    extra.push_str("Using where");
                }
                rows.push(vec![
                    Value::Int(1),
                    Value::Str("SIMPLE".to_string()),
                    Value::Str(qualifier.clone()),
                    Value::Str(ty.to_string()),
                    Value::Str(label.clone()),
                    Value::Str(label),
                    Value::Int(est_rows),
                    Value::Str(extra),
                ]);
            } else {
                if joins_has_extra_condition(join, &sel.filter) && matches!(rplan, Plan::Scan) {
                    meta.using_where = true;
                }
                if matches!(rplan, Plan::Scan) && right_where.is_none() && sel.filter.is_some() {
                    // filter may reference other tables; join condition still filters
                    if join.on.is_some() {
                        meta.using_where = true;
                    }
                }
                let extra = plan_extra(&meta, matches!(rplan, Plan::Scan) && meta.using_where);
                let (ty, key, est_rows) = match &rplan {
                    Plan::Const { label, .. } => ("const", Some(label.clone()), 1),
                    Plan::Ref { label, .. } => ("ref", Some(label.clone()), explain_est_rows(&rplan, est)),
                    Plan::Range { label, .. } => ("range", Some(label.clone()), explain_est_rows(&rplan, est)),
                    Plan::IndexOrder { label, .. } => ("index", Some(label.clone()), est as i64),
                    Plan::Scan => ("ALL", None, est as i64),
                };
                rows.push(vec![
                    Value::Int(1),
                    Value::Str("SIMPLE".to_string()),
                    Value::Str(qualifier.clone()),
                    Value::Str(ty.to_string()),
                    key.as_ref().map(|k| Value::Str(k.clone())).unwrap_or(Value::Null),
                    key.as_ref().map(|k| Value::Str(k.clone())).unwrap_or(Value::Null),
                    Value::Int(est_rows),
                    Value::Str(extra),
                ]);
            }
            let _ = &mut rplan;
            left_cols.extend(right_cols);
        }
        return Ok(Outcome::Rows { columns, rows });
    }

    let filter = sel.filter.clone();
    let mut row = vec![Value::Int(1), Value::Str("SIMPLE".to_string())];
    match sel.table.clone() {
        Some(name) => {
            let (_, logical) = split_table(&name);
            let schema = access.schema(&name).ok_or_else(|| {
                MysqlError::new(
                    1146,
                    "42S02",
                    format!("Table 'yasql.{}' doesn't exist", logical),
                )
            })?;
            let est = access.table_row_count(&name);
            let mut plan = plan_for(&schema, &filter, est);
            if matches!(plan, Plan::Scan) && !sel.order.is_empty() {
                if let Some((label, index_cols, desc)) = order_index_for(&schema, &sel.order) {
                    plan = Plan::IndexOrder {
                        label,
                        index_cols,
                        desc,
                    };
                }
            }
            let meta = plan_meta(&plan, &schema, sel, &filter, est);
            let scan_filter = matches!(&plan, Plan::Scan) && filter.is_some();
            row.push(Value::Str(schema.name.clone()));
            match plan {
                Plan::Const { label, .. } => {
                    row.push(Value::Str("const".to_string()));
                    row.push(Value::Str(label.clone()));
                    row.push(Value::Str(label));
                    row.push(Value::Int(1));
                }
                Plan::Ref { label, index_cols, values, .. } => {
                    let matched = access
                        .lookup_index_eq(&name, &index_cols, &values)?
                        .map(|ids| ids.len() as i64)
                        .unwrap_or(0);
                    row.push(Value::Str("ref".to_string()));
                    row.push(Value::Str(label.clone()));
                    row.push(Value::Str(label));
                    row.push(Value::Int(matched));
                }
                Plan::Range { label, index_cols, ref eq_values, ref lo, ref hi, use_secondary, .. } => {
                    let lo_ref = lo.as_ref().map(|(v, inc)| (v, *inc));
                    let hi_ref = hi.as_ref().map(|(v, inc)| (v, *inc));
                    let ids = if use_secondary {
                        access.lookup_index_range(&name, &index_cols, eq_values, lo_ref, hi_ref)?
                    } else {
                        access.lookup_range(&name, index_cols[0], lo_ref, hi_ref)?
                    };
                    let matched = ids.map(|ids| ids.len() as i64).unwrap_or(0);
                    row.push(Value::Str("range".to_string()));
                    row.push(Value::Str(label.clone()));
                    row.push(Value::Str(label));
                    row.push(Value::Int(matched));
                }
                Plan::IndexOrder { label, index_cols, desc, .. } => {
                    let matched = access
                        .index_entries(&name, &index_cols, &[], None, None, desc)?
                        .map(|e| e.len() as i64)
                        .unwrap_or(0);
                    row.push(Value::Str("index".to_string()));
                    row.push(Value::Str(label.clone()));
                    row.push(Value::Str(label));
                    row.push(Value::Int(matched));
                }
                Plan::Scan => {
                    let rows_est = access.table_row_count(&name) as i64;
                    row.push(Value::Str("ALL".to_string()));
                    row.push(Value::Null);
                    row.push(Value::Null);
                    row.push(Value::Int(rows_est));
                }
            }
            let extra = plan_extra(&meta, scan_filter);
            row.push(Value::Str(extra));
        }
        None => {
            row.push(Value::Null);
            row.push(Value::Str(String::new()));
            row.push(Value::Null);
            row.push(Value::Null);
            row.push(Value::Int(1));
            row.push(Value::Str("No tables used".to_string()));
        }
    }
    Ok(Outcome::Rows { columns, rows: vec![row] })
}

pub(crate) fn joins_has_extra_condition(join: &JoinClause, filter: &Option<Expr>) -> bool {
    join.on.is_some() || filter.is_some()
}

pub const ALL_PRIVILEGES: &[&str] = &[
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "DROP",
    "ALTER",
    "INDEX",
    "REFERENCES",
    "CREATE VIEW",
    "SHOW VIEW",
    "TRIGGER",
    "CREATE ROUTINE",
    "ALTER ROUTINE",
    "EXECUTE",
];

