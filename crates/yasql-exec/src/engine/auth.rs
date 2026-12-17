use super::*;

pub fn normalize_user_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

pub fn current_user_def(access: &dyn TableAccess, session: &Session) -> Option<UserDef> {
    access.get_user(&session.user)
}

pub fn is_superuser(session: &Session) -> bool {
    session.user.eq_ignore_ascii_case("root")
}

pub(crate) fn grant_matches_scope(g: &Grant, db: Option<&str>, table: Option<&str>) -> bool {
    let db_ok = match (&g.db, db) {
        (None, _) => true,
        (Some(gd), Some(d)) => gd.eq_ignore_ascii_case(d),
        (Some(_), None) => false,
    };
    if !db_ok {
        return false;
    }
    match (&g.table, table) {
        (None, _) => true,
        (Some(gt), Some(t)) => gt.eq_ignore_ascii_case(t),
        (Some(_), None) => false,
    }
}

pub fn user_has_privilege(
    user: &UserDef,
    privilege: &str,
    db: Option<&str>,
    table: Option<&str>,
) -> bool {
    for g in &user.grants {
        if !grant_matches_scope(g, db, table) {
            continue;
        }
        if g.privileges
            .iter()
            .any(|p| p.eq_ignore_ascii_case("ALL") || p.eq_ignore_ascii_case(privilege))
        {
            return true;
        }
    }
    false
}

pub fn user_has_any_privilege(
    user: &UserDef,
    privileges: &[&str],
    db: Option<&str>,
    table: Option<&str>,
) -> bool {
    privileges
        .iter()
        .any(|p| user_has_privilege(user, p, db, table))
}

pub fn user_can_see_db(user: &UserDef, db: &str) -> bool {
    user.grants.iter().any(|g| match &g.db {
        None => true,
        Some(gd) => gd.eq_ignore_ascii_case(db),
    })
}

pub fn user_can_access_table(user: &UserDef, db: &str, table: &str) -> bool {
    user.grants.iter().any(|g| {
        grant_matches_scope(g, Some(db), Some(table))
            && (g.privileges.iter().any(|p| !p.is_empty()) || g.grant_option)
    })
}

pub(crate) fn db_denied(user: &str, db: &str) -> MysqlError {
    MysqlError::new(
        1044,
        "42000",
        format!(
            "Access denied for user '{}'@'localhost' to database '{}'",
            user, db
        ),
    )
}

pub(crate) fn table_denied(user: &str, command: &str, table: &str) -> MysqlError {
    MysqlError::new(
        1142,
        "42000",
        format!(
            "{} command denied to user '{}'@'localhost' for table '{}'",
            command, user, table
        ),
    )
}

pub(crate) fn operation_denied(user: &str, what: &str) -> MysqlError {
    MysqlError::new(
        1227,
        "42000",
        format!(
            "Access denied; you need (at least one of) the {} privilege(s) for this operation (user '{}'@'localhost')",
            what, user
        ),
    )
}

pub(crate) fn table_db<'a>(session: &'a Session, table: &'a str) -> (&'a str, &'a str) {
    match table.split_once('.') {
        Some((db, t)) => (db, t),
        None => (session.db_name(), table),
    }
}

pub(crate) fn collect_select_tables<'a>(sel: &'a SelectStmt, out: &mut Vec<&'a str>) {
    if let Some(t) = &sel.table {
        out.push(t.as_str());
    }
    for j in &sel.joins {
        out.push(j.table.as_str());
    }
    for c in &sel.ctes {
        collect_select_tables(&c.query, out);
    }
    if let Some(lb) = &sel.left_branch {
        collect_select_tables(lb, out);
    }
    for b in &sel.set_ops {
        collect_select_tables(&b.stmt, out);
    }
}

pub(crate) fn authorize(storage: &dyn Storage, session: &Session, stmt: &Stmt) -> SqlResult<()> {
    if is_superuser(session) {
        return Ok(());
    }
    let user = storage
        .get_user(&normalize_user_name(&session.user))
        .unwrap_or(UserDef {
            name: session.user.clone(),
            host: "localhost".to_string(),
            password: String::new(),
            grants: Vec::new(),
        });
    let check_table = |table: &str, privs: &[&str], command: &str| -> SqlResult<()> {
        let (db, t) = table_db(session, table);
        if is_information_schema(Some(db)) {
            return Ok(());
        }
        if user_has_any_privilege(&user, privs, Some(db), Some(t)) {
            Ok(())
        } else {
            Err(table_denied(&session.user, command, t))
        }
    };
    match stmt {
        Stmt::Select(sel) => {
            let mut tables = Vec::new();
            collect_select_tables(sel, &mut tables);
            for t in tables {
                check_table(t, &["SELECT"], "SELECT")?;
            }
            Ok(())
        }
        Stmt::Insert { table, .. }
        | Stmt::InsertSelect { table, .. }
        | Stmt::InsertOnDup { table, .. } => check_table(table, &["INSERT"], "INSERT"),
        Stmt::Update { table, .. }
        | Stmt::UpdateJoin { table, .. } => check_table(table, &["UPDATE"], "UPDATE"),
        Stmt::Delete { table, .. }
        | Stmt::DeleteJoin { table, .. } => check_table(table, &["DELETE"], "DELETE"),
        Stmt::CreateTable { name, .. } => check_table(name, &["CREATE"], "CREATE"),
        Stmt::CreateTableLike { name, .. } => check_table(name, &["CREATE"], "CREATE"),
        Stmt::CreateTableAs { name, .. } => check_table(name, &["CREATE"], "CREATE"),
        Stmt::AlterTable { table, .. } => check_table(table, &["ALTER"], "ALTER"),
        Stmt::DropTable { names, .. } => {
            for n in names {
                check_table(n, &["DROP"], "DROP")?;
            }
            Ok(())
        }
        Stmt::Truncate { name } => check_table(name, &["DROP"], "DROP"),
        Stmt::CreateIndex { table, .. } | Stmt::DropIndex { table, .. } => {
            check_table(table, &["INDEX"], "INDEX")
        }
        Stmt::CreateView { name, .. } => {
            let (db, t) = table_db(session, name);
            if user_has_any_privilege(&user, &["CREATE VIEW", "CREATE"], Some(db), Some(t)) {
                Ok(())
            } else {
                Err(table_denied(&session.user, "CREATE VIEW", t))
            }
        }
        Stmt::DropView { names, .. } => {
            for n in names {
                check_table(n, &["DROP"], "DROP")?;
            }
            Ok(())
        }
        Stmt::ShowCreateView { name } => check_table(name, &["SELECT", "SHOW VIEW"], "SHOW"),
        Stmt::CreateTrigger { table, .. } => {
            check_table(table, &["TRIGGER", "CREATE"], "TRIGGER")
        }
        Stmt::CreateRoutine { name, .. } => {
            let (db, t) = table_db(session, name);
            if user_has_any_privilege(&user, &["CREATE ROUTINE", "CREATE"], Some(db), Some(t)) {
                Ok(())
            } else {
                Err(table_denied(&session.user, "CREATE ROUTINE", t))
            }
        }
        Stmt::DropRoutine { name, .. } => {
            let (db, t) = table_db(session, name);
            if user_has_any_privilege(
                &user,
                &["ALTER ROUTINE", "DROP", "ALTER"],
                Some(db),
                Some(t),
            ) {
                Ok(())
            } else {
                Err(table_denied(&session.user, "ALTER ROUTINE", t))
            }
        }
        Stmt::Call { name, .. } => {
            let (db, t) = table_db(session, name);
            if user_has_any_privilege(&user, &["EXECUTE"], Some(db), Some(t)) {
                Ok(())
            } else {
                Err(table_denied(&session.user, "EXECUTE", t))
            }
        }
        Stmt::ShowTables { db, .. } => {
            let db = db.as_deref().unwrap_or_else(|| session.db_name());
            if user_can_see_db(&user, db) {
                Ok(())
            } else {
                Err(db_denied(&session.user, db))
            }
        }
        Stmt::Describe { name, .. }
        | Stmt::ShowIndex { name, .. }
        | Stmt::ShowCreateTable { name } => {
            let (db, t) = table_db(session, name);
            if user_can_access_table(&user, db, t)
                || user_has_privilege(&user, "SELECT", Some(db), Some(t))
            {
                Ok(())
            } else {
                Err(table_denied(&session.user, "SHOW", t))
            }
        }
        Stmt::Use { db } => {
            if user_can_see_db(&user, db) {
                Ok(())
            } else {
                Err(db_denied(&session.user, db))
            }
        }
        Stmt::CreateDatabase { name, .. } => {
            if user_has_privilege(&user, "CREATE", Some(name), None) {
                Ok(())
            } else {
                Err(db_denied(&session.user, name))
            }
        }
        Stmt::DropDatabase { name, .. } => {
            if user_has_privilege(&user, "DROP", Some(name), None) {
                Ok(())
            } else {
                Err(db_denied(&session.user, name))
            }
        }
        Stmt::CreateUser { .. } | Stmt::DropUser { .. } => {
            if user_has_privilege(&user, "CREATE USER", None, None) {
                Ok(())
            } else {
                Err(operation_denied(&session.user, "CREATE USER"))
            }
        }
        Stmt::Grant { .. } | Stmt::Revoke { .. } => {
            if user.grants.iter().any(|g| g.grant_option) {
                Ok(())
            } else {
                Err(operation_denied(&session.user, "GRANT OPTION"))
            }
        }
        Stmt::DropTrigger { .. } => {
            let db = session.db_name();
            if user_can_see_db(&user, db) {
                Ok(())
            } else {
                Err(db_denied(&session.user, db))
            }
        }
        _ => Ok(()),
    }
}

/// Validate/switch current database (used by USE and COM_INIT_DB).
pub fn use_database(storage: &dyn Storage, session: &mut Session, db: &str) -> SqlResult<()> {
    if !storage.database_exists(db) {
        return Err(MysqlError::new(
            1049,
            "42000",
            format!("Unknown database '{}'", db),
        ));
    }
    if !is_superuser(session) {
        let user = storage.get_user(&normalize_user_name(&session.user));
        let allowed = user
            .as_ref()
            .map(|u| user_can_see_db(u, db))
            .unwrap_or(false);
        if !allowed {
            return Err(db_denied(&session.user, db));
        }
    }
    session.db = db.to_string();
    let (cs, coll) = storage
        .database_charset(db)
        .unwrap_or_else(|| ("utf8mb4".to_string(), "utf8mb4_0900_ai_ci".to_string()));
    session.system_vars.insert("character_set_database".to_string(), Value::Str(cs));
    session.system_vars.insert("collation_database".to_string(), Value::Str(coll));
    Ok(())
}

pub(crate) fn dml_table_name(stmt: &Stmt) -> Option<&str> {
    match stmt {
        Stmt::Insert { table, .. } | Stmt::Update { table, .. } | Stmt::Delete { table, .. } => {
            Some(table.as_str())
        }
        _ => None,
    }
}


pub(crate) fn expand_privileges(privs: &[String]) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut grant_option = false;
    for p in privs {
        let up = p.trim().to_ascii_uppercase();
        if up == "ALL" || up == "ALL PRIVILEGES" {
            for ap in ALL_PRIVILEGES {
                if !out.iter().any(|x: &String| x == ap) {
                    out.push((*ap).to_string());
                }
            }
        } else if up == "GRANT OPTION" {
            grant_option = true;
        } else if !up.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(&up)) {
            out.push(up);
        }
    }
    out.sort();
    (out, grant_option)
}

pub(crate) fn normalize_scope(db: &Option<String>, table: &Option<String>) -> (Option<String>, Option<String>) {
    (
        db.as_ref().map(|d| d.to_ascii_lowercase()),
        table.as_ref().map(|t| t.to_ascii_lowercase()),
    )
}

pub(crate) fn exec_create_user(
    access: &mut dyn TableAccess,
    name: &str,
    host: &str,
    password: &str,
    if_not_exists: bool,
) -> SqlResult<Outcome> {
    if access.get_user(name).is_some() {
        if if_not_exists {
            return Ok(Outcome::ok_empty());
        }
        return Err(MysqlError::new(
            1396,
            "HY000",
            format!("Operation CREATE USER failed for '{}'@'{}'", name, host),
        ));
    }
    let user = UserDef {
        name: name.to_string(),
        host: if host.is_empty() { "%" } else { host }.to_string(),
        password: password.to_string(),
        grants: Vec::new(),
    };
    access.create_user(user)?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn exec_drop_user(
    access: &mut dyn TableAccess,
    users: &[(String, String)],
    if_exists: bool,
) -> SqlResult<Outcome> {
    for (name, host) in users {
        if access.get_user(name).is_none() {
            if if_exists {
                continue;
            }
            return Err(MysqlError::new(
                1396,
                "HY000",
                format!("Operation DROP USER failed for '{}'@'{}'", name, host),
            ));
        }
        access.drop_user(name)?;
    }
    Ok(Outcome::ok_empty())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_grant(
    access: &mut dyn TableAccess,
    privileges: &[String],
    db: &Option<String>,
    table: &Option<String>,
    user_name: &str,
    host: &str,
    grant_option: bool,
    identified_by: &Option<String>,
) -> SqlResult<Outcome> {
    let mut user = match access.get_user(user_name) {
        Some(u) => u,
        None => {
            if let Some(pw) = identified_by {
                let u = UserDef {
                    name: user_name.to_string(),
                    host: if host.is_empty() { "%" } else { host }.to_string(),
                    password: pw.clone(),
                    grants: Vec::new(),
                };
                access.create_user(u.clone())?;
                u
            } else {
                return Err(MysqlError::new(
                    1410,
                    "HY000",
                    "You are not allowed to create a user with GRANT",
                ));
            }
        }
    };
    if let Some(pw) = identified_by {
        user.password = pw.clone();
    }
    let (privs, extra_go) = expand_privileges(privileges);
    let go = grant_option || extra_go;
    let (db, table) = normalize_scope(db, table);
    if let Some(g) = user
        .grants
        .iter_mut()
        .find(|g| g.db == db && g.table == table)
    {
        for p in privs {
            if !g.privileges.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
                g.privileges.push(p);
            }
        }
        g.grant_option |= go;
    } else {
        user.grants.push(Grant {
            db,
            table,
            privileges: privs,
            grant_option: go,
        });
    }
    access.replace_user(user)?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn exec_revoke(
    access: &mut dyn TableAccess,
    privileges: &[String],
    db: &Option<String>,
    table: &Option<String>,
    user_name: &str,
    host: &str,
) -> SqlResult<Outcome> {
    let mut user = access.get_user(user_name).ok_or_else(|| {
        MysqlError::new(
            1141,
            "42000",
            format!(
                "There is no such grant defined for user '{}' on host '{}'",
                user_name, host
            ),
        )
    })?;
    let all_revoke = privileges
        .iter()
        .any(|p| p.eq_ignore_ascii_case("ALL") || p.eq_ignore_ascii_case("ALL PRIVILEGES"));
    let revoke_go = privileges
        .iter()
        .any(|p| p.eq_ignore_ascii_case("GRANT OPTION"));
    let (revoked, _) = expand_privileges(privileges);
    let (db, table) = normalize_scope(db, table);
    let mut kept = Vec::new();
    for mut g in user.grants.into_iter() {
        if g.db == db && g.table == table {
            if all_revoke {
                g.privileges.clear();
            } else if !revoked.is_empty() {
                g.privileges
                    .retain(|p| !revoked.iter().any(|r| r.eq_ignore_ascii_case(p)));
            }
            if revoke_go {
                g.grant_option = false;
            }
            if g.privileges.is_empty() && !g.grant_option {
                continue;
            }
        }
        kept.push(g);
    }
    user.grants = kept;
    access.replace_user(user)?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn exec_show_grants(
    access: &dyn TableAccess,
    session: &Session,
    user: Option<&str>,
    host: Option<&str>,
) -> SqlResult<Outcome> {
    let target_name = user.unwrap_or(&session.user).to_string();
    let udef = access.get_user(&target_name).ok_or_else(|| {
        MysqlError::new(
            1141,
            "42000",
            format!(
                "There is no such grant defined for user '{}' on host '{}'",
                target_name,
                host.unwrap_or("%")
            ),
        )
    })?;
    let show_host = host
        .map(|h| h.to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| udef.host.clone());
    let col_name = format!("Grants for {}@{}", target_name, show_host);
    let mut rows = Vec::new();
    if udef.grants.is_empty() {
        rows.push(vec![Value::Str(format!(
            "GRANT USAGE ON *.* TO '{}'@'{}'",
            target_name, show_host
        ))]);
    } else {
        for g in &udef.grants {
            let priv_text = if g.privileges.iter().any(|p| p.eq_ignore_ascii_case("ALL"))
                || ALL_PRIVILEGES.iter().all(|ap| {
                    g.privileges
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(ap))
                }) {
                "ALL PRIVILEGES".to_string()
            } else if g.privileges.is_empty() {
                "USAGE".to_string()
            } else {
                let mut ps = g.privileges.clone();
                ps.sort();
                ps.join(", ")
            };
            let scope = match (&g.db, &g.table) {
                (None, _) => "*.*".to_string(),
                (Some(db), None) => format!("`{}`.*", db),
                (Some(db), Some(t)) => format!("`{}`.`{}`", db, t),
            };
            let mut line = format!(
                "GRANT {} ON {} TO '{}'@'{}'",
                priv_text, scope, target_name, show_host
            );
            if g.grant_option {
                line.push_str(" WITH GRANT OPTION");
            }
            rows.push(vec![Value::Str(line)]);
        }
    }
    Ok(Outcome::Rows {
        columns: vec![Column::new(&col_name, DataType::VarChar(1024))],
        rows,
    })
}

