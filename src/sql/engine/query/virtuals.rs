use super::*;

#[derive(Clone)]
pub(crate) struct VirtualTable {
    pub(crate) columns: Vec<Column>,
    pub(crate) rows: Vec<StoredRow>,
}

pub(crate) type VirtualMap = HashMap<String, VirtualTable>;

pub(crate) fn lookup_virtual<'a>(virtuals: &'a VirtualMap, name: &str) -> Option<&'a VirtualTable> {
    if virtuals.is_empty() {
        return None;
    }
    let logical = split_table(name).1.to_ascii_lowercase();
    virtuals
        .get(&logical)
        .or_else(|| virtuals.get(&name.to_ascii_lowercase()))
}

pub(crate) fn outcome_to_virtual(out: Outcome, aliases: &[String]) -> SqlResult<VirtualTable> {
    match out {
        Outcome::Rows { mut columns, rows } => {
            if !aliases.is_empty() && aliases.len() != columns.len() {
                return Err(MysqlError::new(
                    1353,
                    "HY000",
                    "In definition of view, derived table or common table expression, SELECT list and column names list have different column counts",
                ));
            }
            for (i, c) in columns.iter_mut().enumerate() {
                c.qualifier = "".into();
                if let Some(name) = aliases.get(i) {
                    c.name = (name.clone()).into();
                }
            }
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, values)| StoredRow::new(i as u64 + 1, values))
                .collect();
            Ok(VirtualTable { columns, rows })
        }
        _ => Err(MysqlError::new(
            1105,
            "HY000",
            "query did not return a result set",
        )),
    }
}

pub(crate) fn materialize_view(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    virtuals: &VirtualMap,
) -> SqlResult<Option<VirtualTable>> {
    let Some(vd) = access.view(name) else {
        return Ok(None);
    };
    std::thread_local! {
        static VIEW_STACK: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let key = split_table(name).1.to_ascii_lowercase();
    let cycle = VIEW_STACK.with(|st| st.borrow().iter().any(|x| x == &key));
    if cycle {
        return Err(MysqlError::new(
            1462,
            "HY000",
            format!("View '{}' references itself", name),
        ));
    }
    VIEW_STACK.with(|st| st.borrow_mut().push(key));
    let result = (|| -> SqlResult<VirtualTable> {
        let stmt = crate::sql::parser::parse(&vd.query_sql)?;
        let sel = match stmt {
            Stmt::Select(sel) => sel,
            _ => {
                return Err(MysqlError::new(
                    1064,
                    "42000",
                    "view definition must be a SELECT statement",
                ))
            }
        };
        let resolved = resolve_select(access, session, &sel, virtuals)?;
        let out = exec_select_query(access, session, &resolved, virtuals)?;
        outcome_to_virtual(out, &vd.columns)
    })();
    VIEW_STACK.with(|st| {
        st.borrow_mut().pop();
    });
    result.map(Some)
}

thread_local! {
    static ACTIVE_VIRTUALS: std::cell::RefCell<Vec<VirtualMap>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) struct VirtualGuard;
impl Drop for VirtualGuard {
    fn drop(&mut self) {
        ACTIVE_VIRTUALS.with(|st| {
            st.borrow_mut().pop();
        });
    }
}

pub(crate) fn push_virtuals(v: &VirtualMap) -> VirtualGuard {
    ACTIVE_VIRTUALS.with(|st| st.borrow_mut().push(v.clone()));
    VirtualGuard
}

pub(crate) fn current_virtuals() -> VirtualMap {
    ACTIVE_VIRTUALS.with(|st| st.borrow().last().cloned().unwrap_or_default())
}
