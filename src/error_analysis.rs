//! Compile-time optional error collection and analysis.
//!
//! Enabled with Cargo feature `error-analysis` (`cargo build --features
//! error-analysis`). In default builds every entry point compiles to a no-op
//! stub with no global state or allocation overhead.

/// Whether this binary was compiled with the `error-analysis` feature.
pub const ENABLED: bool = cfg!(feature = "error-analysis");

/// Static analysis attached to an error code; useful both in JSON logs and in
/// the bounded in-memory collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorAnalysis {
    pub category: &'static str,
    pub severity: &'static str,
    pub hint: &'static str,
}

/// Classify a MySQL error code/state/message into a coarse category and hint.
pub fn analyze(code: u16, state: &str, _message: &str) -> ErrorAnalysis {
    let (category, severity, hint) = match code {
        1040 => (
            "resource",
            "server",
            "Connection limit reached; raise --max-connections or reduce concurrency.",
        ),
        1044 | 1045 | 1141 | 1142 | 1227 | 1396 => (
            "auth",
            "security",
            "Check credentials, user/host and GRANT/REVOKE privileges.",
        ),
        1193 | 1228 | 1229 | 1231 | 1238 | 1265 => (
            "config",
            "client",
            "Check system variable name, scope and allowed values.",
        ),
        1064 | 1065 | 1149 => (
            "syntax",
            "client",
            "Check SQL syntax near the reported token.",
        ),
        1046 | 1049 | 1050 | 1051 | 1052 | 1054 | 1060 | 1061 | 1066 | 1068 | 1072
        | 1091 | 1146 | 1304 | 1305 | 1353 | 1359 | 1360 | 1462 => (
            "name_resolution",
            "client",
            "Check database/table/column/alias/function names and current database.",
        ),
        1205 => (
            "lock",
            "concurrency",
            "Lock wait timeout; shorten transactions or tune innodb_lock_wait_timeout.",
        ),
        1213 => (
            "deadlock",
            "concurrency",
            "Deadlock or commit conflict; retry the transaction with consistent lock order.",
        ),
        1568 => (
            "transaction",
            "client",
            "Do not change session isolation level while a transaction is active.",
        ),
        1048 | 1062 | 1063 | 1067 | 1071 | 1075 | 1089 | 1136 | 1170 | 1215 | 1216
        | 1217 | 1451 | 1452 | 1701 | 1822 | 1826 | 1830 | 3730 => (
            "constraint",
            "client",
            "Check NOT NULL/UNIQUE/PRIMARY KEY/index/foreign-key constraints and column types.",
        ),
        1264 | 1292 | 1364 | 1366 | 1406 => (
            "data",
            "client",
            "Check value type, range, precision/scale and date/time formatting.",
        ),
        1221 | 1235 | 3593 => (
            "unsupported",
            "feature",
            "Feature is outside the current yasql compatibility boundary.",
        ),
        _ => {
            if state.starts_with("28") {
                ("auth", "security", "Check credentials and grants.")
            } else if state.starts_with("22") {
                ("data", "client", "Check data value type/range/formatting.")
            } else if state.starts_with("23") {
                ("constraint", "client", "Check constraints and key consistency.")
            } else if state.starts_with("42") {
                ("syntax", "client", "Check SQL syntax and object names.")
            } else {
                ("other", "general", "Inspect the SQLSTATE, message and statement context.")
            }
        }
    };
    ErrorAnalysis {
        category,
        severity,
        hint,
    }
}

#[cfg(not(feature = "error-analysis"))]
mod imp {
    /// No-op in default builds.
    #[inline]
    pub fn record(_code: u16, _state: &str, _message: &str, _db: &str, _sql: &str) {}

    /// No-op in default builds.
    #[inline]
    pub fn reset() {}

    /// No rows are exposed unless the feature is compiled in.
    #[inline]
    pub fn status_rows() -> Vec<(String, String)> {
        Vec::new()
    }

    /// No summary fields are emitted in default builds.
    #[inline]
    pub fn summary_fields() -> Vec<(&'static str, String)> {
        Vec::new()
    }

    /// Always reports disabled when the feature is absent.
    pub fn snapshot_json() -> String {
        "{\"enabled\":false,\"total\":0,\"unique_codes\":0,\"recent\":[]}".to_string()
    }
}

#[cfg(feature = "error-analysis")]
mod imp {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Mutex, OnceLock};

    const MAX_RECENT: usize = 200;
    const MAX_TEXT: usize = 512;

    #[derive(Debug, Clone)]
    struct Sample {
        code: u16,
        state: String,
        message: String,
        category: &'static str,
        severity: &'static str,
        hint: &'static str,
        db: String,
        sql: String,
    }

    #[derive(Default)]
    struct Stats {
        total: u64,
        by_code: BTreeMap<u16, u64>,
        by_category: BTreeMap<&'static str, u64>,
        by_state: BTreeMap<String, u64>,
        recent: VecDeque<Sample>,
    }

    fn stats() -> &'static Mutex<Stats> {
        static STATS: OnceLock<Mutex<Stats>> = OnceLock::new();
        STATS.get_or_init(|| Mutex::new(Stats::default()))
    }

    fn truncate(s: &str, max: usize) -> String {
        if s.chars().count() <= max {
            s.to_string()
        } else {
            let mut out: String = s.chars().take(max).collect();
            out.push('…');
            out
        }
    }

    pub fn record(code: u16, state: &str, message: &str, db: &str, sql: &str) {
        let analysis = analyze(code, state, message);
        let sample = Sample {
            code,
            state: state.to_string(),
            message: truncate(message, MAX_TEXT),
            category: analysis.category,
            severity: analysis.severity,
            hint: analysis.hint,
            db: db.to_string(),
            sql: truncate(sql, MAX_TEXT),
        };
        let mut st = stats().lock().unwrap_or_else(|e| e.into_inner());
        st.total += 1;
        *st.by_code.entry(code).or_insert(0) += 1;
        *st.by_category.entry(analysis.category).or_insert(0) += 1;
        *st.by_state.entry(state.to_string()).or_insert(0) += 1;
        if st.recent.len() >= MAX_RECENT {
            st.recent.pop_front();
        }
        st.recent.push_back(sample);
    }

    pub fn reset() {
        *stats().lock().unwrap_or_else(|e| e.into_inner()) = Stats::default();
    }

    pub fn status_rows() -> Vec<(String, String)> {
        let st = stats().lock().unwrap_or_else(|e| e.into_inner());
        let mut rows = vec![
            ("Error_analysis_enabled".to_string(), "ON".to_string()),
            ("Error_total".to_string(), st.total.to_string()),
            (
                "Error_unique_codes".to_string(),
                st.by_code.len().to_string(),
            ),
            (
                "Error_recent_samples".to_string(),
                st.recent.len().to_string(),
            ),
        ];
        for (cat, count) in &st.by_category {
            rows.push((format!("Error_category_{}", cat), count.to_string()));
        }
        for (code, count) in &st.by_code {
            rows.push((format!("Error_code_{:04}", code), count.to_string()));
        }
        rows
    }

    pub fn summary_fields() -> Vec<(&'static str, String)> {
        let st = stats().lock().unwrap_or_else(|e| e.into_inner());
        let (top_code, top_count) = st
            .by_code
            .iter()
            .max_by_key(|(_, count)| *count)
            .map(|(code, count)| (code.to_string(), count.to_string()))
            .unwrap_or_else(|| (String::new(), "0".to_string()));
        let categories = serde_json::to_string(&st.by_category).unwrap_or_default();
        vec![
            ("total", st.total.to_string()),
            ("unique_codes", st.by_code.len().to_string()),
            ("top_code", top_code),
            ("top_code_count", top_count),
            ("categories", categories),
            ("recent_samples", st.recent.len().to_string()),
        ]
    }

    pub fn snapshot_json() -> String {
        let st = stats().lock().unwrap_or_else(|e| e.into_inner());
        let recent: Vec<serde_json::Value> = st
            .recent
            .iter()
            .map(|s| {
                serde_json::json!({
                    "code": s.code,
                    "state": s.state,
                    "message": s.message,
                    "category": s.category,
                    "severity": s.severity,
                    "hint": s.hint,
                    "db": s.db,
                    "sql": s.sql,
                })
            })
            .collect();
        serde_json::json!({
            "enabled": true,
            "total": st.total,
            "unique_codes": st.by_code.len(),
            "by_code": st.by_code,
            "by_category": st.by_category,
            "by_state": st.by_state,
            "recent": recent,
        })
        .to_string()
    }
}

pub use imp::{record, reset, snapshot_json, status_rows, summary_fields};
