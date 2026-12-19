//! Row/table/gap lock manager with wait timeout (1205) and deadlock detection (1213).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::KeyPart;
use yasql_core::types::{MysqlError, SqlResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbLockMode {
    IntentionShared,
    IntentionExclusive,
    Shared,
    Exclusive,
}

/// Inclusive/exclusive range boundary for gap/next-key locks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GapBound {
    Unbounded,
    Included(KeyPart),
    Excluded(KeyPart),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LockKey {
    Table(String),
    Row(String, u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GapKey {
    table: String,
    column: String,
    lo: GapBound,
    hi: GapBound,
}

impl GapKey {
    fn contains(&self, v: &KeyPart) -> bool {
        let lower = match &self.lo {
            GapBound::Unbounded => true,
            GapBound::Included(b) => v >= b,
            GapBound::Excluded(b) => v > b,
        };
        let upper = match &self.hi {
            GapBound::Unbounded => true,
            GapBound::Included(b) => v <= b,
            GapBound::Excluded(b) => v < b,
        };
        lower && upper
    }
}

impl LockKey {
    fn is_row(&self) -> bool {
        matches!(self, LockKey::Row(..))
    }
}

#[derive(Clone)]
struct Holder {
    mode: DbLockMode,
    created_seq: u64,
    /// Upgrades `(seq, previous_mode)` so rollback to savepoint restores S/X.
    prior: Vec<(u64, DbLockMode)>,
}

#[derive(Default)]
struct LockEntry {
    holders: HashMap<u32, Holder>,
}

#[derive(Clone)]
struct GapLockEntry {
    conn: u32,
    key: GapKey,
    mode: DbLockMode,
    created_seq: u64,
    prior: Vec<(u64, DbLockMode)>,
}

#[derive(Clone)]
struct InsertIntention {
    conn: u32,
    table: String,
    column: String,
    value: KeyPart,
    seq: u64,
}

#[derive(Clone)]
enum WaitState {
    Lock {
        key: LockKey,
        mode: DbLockMode,
    },
    Gap {
        key: GapKey,
    },
    InsertIntention {
        table: String,
        column: String,
        value: KeyPart,
    },
}

#[derive(Default)]
struct LockState {
    entries: HashMap<LockKey, LockEntry>,
    gaps: Vec<GapLockEntry>,
    inserts: Vec<InsertIntention>,
    waiting: HashMap<u32, WaitState>,
    next_seq: u64,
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

    fn recount(st: &LockState, held: &AtomicUsize) {
        let n = st.entries.len() + st.gaps.len() + st.inserts.len();
        held.store(n, Ordering::Relaxed);
    }

    fn can_grant(st: &LockState, conn: u32, key: &LockKey, mode: DbLockMode) -> bool {
        match st.entries.get(key) {
            None => true,
            Some(entry) => entry.holders.iter().all(|(other, h)| {
                *other == conn || !modes_conflict(key, mode, h.mode)
            }),
        }
    }

    fn grant(st: &mut LockState, conn: u32, key: &LockKey, mode: DbLockMode) {
        st.next_seq = st.next_seq.saturating_add(1);
        let seq = st.next_seq;
        let entry = st.entries.entry(key.clone()).or_default();
        if let Some(h) = entry.holders.get_mut(&conn) {
            let merged = merge_mode(h.mode, mode);
            if merged != h.mode {
                h.prior.push((seq, h.mode));
                h.mode = merged;
            }
        } else {
            entry.holders.insert(
                conn,
                Holder {
                    mode,
                    created_seq: seq,
                    prior: Vec::new(),
                },
            );
        }
    }

    fn blockers(st: &LockState, node: u32) -> Vec<u32> {
        let Some(wait) = st.waiting.get(&node) else {
            return Vec::new();
        };
        match wait {
            WaitState::Lock { key, mode } => match st.entries.get(key) {
                None => Vec::new(),
                Some(entry) => entry
                    .holders
                    .iter()
                    .filter(|(other, h)| **other != node && modes_conflict(key, *mode, h.mode))
                    .map(|(other, _)| *other)
                    .collect(),
            },
            WaitState::Gap { key, .. } => st
                .inserts
                .iter()
                .filter(|ins| {
                    ins.conn != node
                        && ins.table == key.table
                        && ins.column == key.column
                        && key.contains(&ins.value)
                })
                .map(|ins| ins.conn)
                .collect(),
            WaitState::InsertIntention {
                table,
                column,
                value,
            } => st
                .gaps
                .iter()
                .filter(|g| {
                    g.conn != node
                        && g.key.table == *table
                        && g.key.column == *column
                        && g.key.contains(value)
                })
                .map(|g| g.conn)
                .collect(),
        }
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

    fn wait_deadline(wait_ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(wait_ms)
    }

    fn acquire(&self, conn: u32, key: LockKey, mode: DbLockMode, wait_ms: u64) -> SqlResult<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Self::wait_deadline(wait_ms);
        loop {
            if Self::can_grant(&st, conn, &key, mode) {
                st.waiting.remove(&conn);
                Self::grant(&mut st, conn, &key, mode);
                Self::recount(&st, &self.entries_held);
                self.cond.notify_all();
                return Ok(());
            }
            st.waiting.insert(
                conn,
                WaitState::Lock {
                    key: key.clone(),
                    mode,
                },
            );
            if Self::has_deadlock(&st, conn) {
                st.waiting.remove(&conn);
                return Err(deadlock_error());
            }
            let now = Instant::now();
            if now >= deadline {
                st.waiting.remove(&conn);
                return Err(timeout_error());
            }
            let (guard, _) = self
                .cond
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    fn grant_gap(st: &mut LockState, conn: u32, key: GapKey, mode: DbLockMode) -> bool {
        if let Some(e) = st
            .gaps
            .iter_mut()
            .find(|e| e.conn == conn && e.key == key)
        {
            let merged = merge_mode(e.mode, mode);
            if merged != e.mode {
                st.next_seq = st.next_seq.saturating_add(1);
                let seq = st.next_seq;
                e.prior.push((seq, e.mode));
                e.mode = merged;
            }
            return false;
        }
        st.next_seq = st.next_seq.saturating_add(1);
        let seq = st.next_seq;
        st.gaps.push(GapLockEntry {
            conn,
            key,
            mode,
            created_seq: seq,
            prior: Vec::new(),
        });
        true
    }

    fn gap_blocked(st: &LockState, conn: u32, key: &GapKey) -> bool {
        st.inserts.iter().any(|ins| {
            ins.conn != conn
                && ins.table == key.table
                && ins.column == key.column
                && key.contains(&ins.value)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn lock_gap(
        &self,
        conn: u32,
        table: &str,
        column: &str,
        lo: GapBound,
        hi: GapBound,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        let key = GapKey {
            table: table.to_ascii_lowercase(),
            column: column.to_string(),
            lo,
            hi,
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Self::wait_deadline(wait_ms);
        loop {
            if !Self::gap_blocked(&st, conn, &key) {
                st.waiting.remove(&conn);
                Self::grant_gap(&mut st, conn, key.clone(), mode);
                Self::recount(&st, &self.entries_held);
                self.cond.notify_all();
                return Ok(());
            }
            st.waiting.insert(
                conn,
                WaitState::Gap {
                    key: key.clone(),
                },
            );
            if Self::has_deadlock(&st, conn) {
                st.waiting.remove(&conn);
                return Err(deadlock_error());
            }
            let now = Instant::now();
            if now >= deadline {
                st.waiting.remove(&conn);
                return Err(timeout_error());
            }
            let (guard, _) = self
                .cond
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    fn insert_blocked(st: &LockState, conn: u32, table: &str, column: &str, value: &KeyPart) -> bool {
        st.gaps.iter().any(|g| {
            g.conn != conn
                && g.key.table.eq_ignore_ascii_case(table)
                && g.key.column == column
                && g.key.contains(value)
        })
    }

    fn grant_insert(
        st: &mut LockState,
        conn: u32,
        table: &str,
        column: &str,
        value: &KeyPart,
    ) {
        if st.inserts.iter().any(|i| {
            i.conn == conn
                && i.table.eq_ignore_ascii_case(table)
                && i.column == column
                && i.value == *value
        }) {
            return;
        }
        st.next_seq = st.next_seq.saturating_add(1);
        let seq = st.next_seq;
        st.inserts.push(InsertIntention {
            conn,
            table: table.to_ascii_lowercase(),
            column: column.to_string(),
            value: value.clone(),
            seq,
        });
    }

    pub fn lock_insert_intention(
        &self,
        conn: u32,
        table: &str,
        column: &str,
        value: &KeyPart,
        wait_ms: u64,
    ) -> SqlResult<()> {
        let table_l = table.to_ascii_lowercase();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Self::wait_deadline(wait_ms);
        loop {
            if !Self::insert_blocked(&st, conn, &table_l, column, value) {
                st.waiting.remove(&conn);
                Self::grant_insert(&mut st, conn, &table_l, column, value);
                Self::recount(&st, &self.entries_held);
                self.cond.notify_all();
                return Ok(());
            }
            st.waiting.insert(
                conn,
                WaitState::InsertIntention {
                    table: table_l.clone(),
                    column: column.to_string(),
                    value: value.clone(),
                },
            );
            if Self::has_deadlock(&st, conn) {
                st.waiting.remove(&conn);
                return Err(deadlock_error());
            }
            let now = Instant::now();
            if now >= deadline {
                st.waiting.remove(&conn);
                return Err(timeout_error());
            }
            let (guard, _) = self
                .cond
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    pub fn lock_checkpoint(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
    }

    pub fn rollback_to(&self, conn: u32, checkpoint: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut empty_keys = Vec::new();
        for (key, entry) in st.entries.iter_mut() {
            let mut remove_conn = false;
            if let Some(h) = entry.holders.get_mut(&conn) {
                if h.created_seq > checkpoint {
                    remove_conn = true;
                } else {
                    while let Some(&(seq, prev)) = h.prior.last() {
                        if seq > checkpoint {
                            h.prior.pop();
                            h.mode = prev;
                        } else {
                            break;
                        }
                    }
                }
            }
            if remove_conn {
                entry.holders.remove(&conn);
            }
            if entry.holders.is_empty() {
                empty_keys.push(key.clone());
            }
        }
        for key in empty_keys {
            st.entries.remove(&key);
        }
        st.gaps.retain_mut(|g| {
            if g.conn != conn {
                return true;
            }
            if g.created_seq > checkpoint {
                return false;
            }
            while let Some(&(seq, prev)) = g.prior.last() {
                if seq > checkpoint {
                    g.prior.pop();
                    g.mode = prev;
                } else {
                    break;
                }
            }
            true
        });
        st.inserts
            .retain(|i| !(i.conn == conn && i.seq > checkpoint));
        Self::recount(&st, &self.entries_held);
        self.cond.notify_all();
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
        }
        Self::recount(&st, &self.entries_held);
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
        for k in empty {
            st.entries.remove(&k);
        }
        st.gaps.retain(|g| g.conn != conn);
        st.inserts.retain(|i| i.conn != conn);
        Self::recount(&st, &self.entries_held);
        self.cond.notify_all();
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_lock_conflict_and_savepoint_mode_restore() {
        let lm = LockManager::new();
        // S lock, savepoint, upgrade to X, rollback to savepoint restores S.
        lm.lock_row(1, "t", 1, DbLockMode::Shared, 0).unwrap();
        let cp = lm.lock_checkpoint();
        lm.lock_row(1, "t", 1, DbLockMode::Exclusive, 0).unwrap();
        lm.rollback_to(1, cp);
        lm.lock_row(2, "t", 1, DbLockMode::Shared, 0).unwrap();

        // Range gap lock blocks an insert intention inside, allows outside.
        lm.lock_gap(
            1,
            "t",
            "col:0",
            GapBound::Included(KeyPart::Int(10)),
            GapBound::Included(KeyPart::Int(20)),
            DbLockMode::Exclusive,
            0,
        )
        .unwrap();
        assert_eq!(
            lm.lock_insert_intention(2, "t", "col:0", &KeyPart::Int(15), 0)
                .unwrap_err()
                .code,
            1205
        );
        lm.lock_insert_intention(2, "t", "col:0", &KeyPart::Int(25), 0)
            .unwrap();
        lm.release_all(1);
        lm.release_all(2);
        assert!(!lm.has_entries());
    }
}
