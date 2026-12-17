//! Row/table lock manager with wait timeout (1205) and deadlock detection (1213).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use yasql_core::types::{MysqlError, SqlResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbLockMode {
    IntentionShared,
    IntentionExclusive,
    Shared,
    Exclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LockKey {
    Table(String),
    Row(String, u64),
}

impl LockKey {
    fn is_row(&self) -> bool {
        matches!(self, LockKey::Row(..))
    }
}

#[derive(Default)]
struct LockEntry {
    holders: HashMap<u32, DbLockMode>,
}

#[derive(Default)]
struct LockState {
    entries: HashMap<LockKey, LockEntry>,
    waiting: HashMap<u32, (LockKey, DbLockMode)>,
}

#[derive(Default)]
pub struct LockManager {
    state: Mutex<LockState>,
    cond: Condvar,
    entries_held: AtomicUsize,
}

fn abs_error(code: u16, state: &'static str, msg: impl Into<String>) -> MysqlError {
    MysqlError::new(code, state, msg)
}

fn deadlock_error() -> MysqlError {
    abs_error(
        1213,
        "40001",
        "Deadlock found when trying to get lock; try restarting transaction",
    )
}

fn timeout_error() -> MysqlError {
    abs_error(
        1205,
        "HY000",
        "Lock wait timeout exceeded; try restarting transaction",
    )
}

fn merge_mode(old: DbLockMode, new: DbLockMode) -> DbLockMode {
    use DbLockMode::*;
    if old == Exclusive || new == Exclusive {
        Exclusive
    } else if old == Shared || new == Shared {
        Shared
    } else if old == IntentionExclusive || new == IntentionExclusive {
        IntentionExclusive
    } else {
        IntentionShared
    }
}

fn modes_conflict(key: &LockKey, a: DbLockMode, b: DbLockMode) -> bool {
    use DbLockMode::*;
    if key.is_row() {
        return a == Exclusive || b == Exclusive;
    }
    match (a, b) {
        (Exclusive, _) | (_, Exclusive) => true,
        (Shared, Shared) | (Shared, IntentionShared) | (IntentionShared, Shared) => false,
        (Shared, _) | (_, Shared) => true,
        (IntentionShared, _) | (_, IntentionShared) => false,
        (IntentionExclusive, IntentionExclusive) => false,
    }
}

impl LockManager {
    pub fn new() -> LockManager {
        LockManager::default()
    }

    fn can_grant(st: &LockState, conn: u32, key: &LockKey, mode: DbLockMode) -> bool {
        match st.entries.get(key) {
            None => true,
            Some(entry) => entry
                .holders
                .iter()
                .all(|(other, other_mode)| *other == conn || !modes_conflict(key, mode, *other_mode)),
        }
    }

    fn grant(st: &mut LockState, conn: u32, key: &LockKey, mode: DbLockMode) -> bool {
        let is_new_entry = !st.entries.contains_key(key);
        let entry = st.entries.entry(key.clone()).or_default();
        let merged = match entry.holders.get(&conn) {
            Some(old) => merge_mode(*old, mode),
            None => mode,
        };
        entry.holders.insert(conn, merged);
        is_new_entry
    }

    fn blockers(st: &LockState, node: u32) -> Vec<u32> {
        let Some((key, mode)) = st.waiting.get(&node) else {
            return Vec::new();
        };
        let Some(entry) = st.entries.get(key) else {
            return Vec::new();
        };
        entry
            .holders
            .iter()
            .filter(|(other, other_mode)| {
                **other != node && modes_conflict(key, *mode, **other_mode)
            })
            .map(|(other, _)| *other)
            .collect()
    }

    fn reaches(st: &LockState, from: u32, target: u32, visited: &mut HashSet<u32>) -> bool {
        if !visited.insert(from) {
            return false;
        }
        for b in LockManager::blockers(st, from) {
            if b == target || LockManager::reaches(st, b, target, visited) {
                return true;
            }
        }
        false
    }

    fn has_deadlock(st: &LockState, conn: u32) -> bool {
        let mut visited = HashSet::new();
        visited.insert(conn);
        for b in LockManager::blockers(st, conn) {
            if b == conn || LockManager::reaches(st, b, conn, &mut visited) {
                return true;
            }
        }
        false
    }

    fn acquire(&self, conn: u32, key: LockKey, mode: DbLockMode, wait_ms: u64) -> SqlResult<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            if LockManager::can_grant(&st, conn, &key, mode) {
                st.waiting.remove(&conn);
                if LockManager::grant(&mut st, conn, &key, mode) {
                    self.entries_held.fetch_add(1, Ordering::Relaxed);
                }
                self.cond.notify_all();
                return Ok(());
            }
            st.waiting.insert(conn, (key.clone(), mode));
            if LockManager::has_deadlock(&st, conn) {
                st.waiting.remove(&conn);
                return Err(deadlock_error());
            }
            let now = Instant::now();
            if now >= deadline {
                st.waiting.remove(&conn);
                return Err(timeout_error());
            }
            let (guard, res) = self
                .cond
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            let _ = res;
        }
    }

    /// True when any connection currently holds a persistent lock entry.
    pub fn has_entries(&self) -> bool {
        self.entries_held.load(Ordering::Relaxed) > 0
    }

    pub fn lock_table(
        &self,
        conn: u32,
        table: &str,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.acquire(conn, LockKey::Table(table.to_ascii_lowercase()), mode, wait_ms)
    }

    pub fn lock_row(
        &self,
        conn: u32,
        table: &str,
        row: u64,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.acquire(
            conn,
            LockKey::Row(table.to_ascii_lowercase(), row),
            mode,
            wait_ms,
        )
    }

    /// Wait until a row lock could be granted, then release immediately.
    /// Used by autocommit statements so they observe explicit-transaction
    /// locks without serialising group-committed writers.
    pub fn probe_row(
        &self,
        conn: u32,
        table: &str,
        row: u64,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        let key = LockKey::Row(table.to_ascii_lowercase(), row);
        self.acquire(conn, key.clone(), mode, wait_ms)?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed_entry = false;
        if let Some(entry) = st.entries.get_mut(&key) {
            entry.holders.remove(&conn);
            if entry.holders.is_empty() {
                removed_entry = true;
            }
        }
        if removed_entry {
            st.entries.remove(&key);
            self.entries_held.fetch_sub(1, Ordering::Relaxed);
        }
        self.cond.notify_all();
        Ok(())
    }

    pub fn release_all(&self, conn: u32) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.waiting.remove(&conn);
        let mut empty = Vec::new();
        for (key, entry) in st.entries.iter_mut() {
            entry.holders.remove(&conn);
            if entry.holders.is_empty() {
                empty.push(key.clone());
            }
        }
        let removed = empty.len();
        for k in empty {
            st.entries.remove(&k);
        }
        if removed > 0 {
            self.entries_held.fetch_sub(removed, Ordering::Relaxed);
        }
        self.cond.notify_all();
    }
}
