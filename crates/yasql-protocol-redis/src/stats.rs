//! Process-wide Redis INFO counters.
use std::sync::atomic::{AtomicU64, Ordering};

static COMMANDS: AtomicU64 = AtomicU64::new(0);
static CONNECTIONS: AtomicU64 = AtomicU64::new(0);
static ACTIVE_CONNECTIONS: AtomicU64 = AtomicU64::new(0);
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static EXPIRED: AtomicU64 = AtomicU64::new(0);
static EVICTED: AtomicU64 = AtomicU64::new(0);

pub fn command() { COMMANDS.fetch_add(1, Ordering::Relaxed); }
pub fn connection_open() {
    CONNECTIONS.fetch_add(1, Ordering::Relaxed);
    ACTIVE_CONNECTIONS.fetch_add(1, Ordering::Relaxed);
}
pub fn connection_close() { ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::Relaxed); }
pub fn hit() { HITS.fetch_add(1, Ordering::Relaxed); }
pub fn miss() { MISSES.fetch_add(1, Ordering::Relaxed); }
pub fn expired() { EXPIRED.fetch_add(1, Ordering::Relaxed); }
pub fn evicted(n: u64) { EVICTED.fetch_add(n, Ordering::Relaxed); }
pub fn reset() {
    COMMANDS.store(0, Ordering::Relaxed);
    CONNECTIONS.store(0, Ordering::Relaxed);
    HITS.store(0, Ordering::Relaxed);
    MISSES.store(0, Ordering::Relaxed);
    EXPIRED.store(0, Ordering::Relaxed);
    EVICTED.store(0, Ordering::Relaxed);
}

pub struct Snapshot {
    pub commands: u64,
    pub connections: u64,
    pub active: u64,
    pub hits: u64,
    pub misses: u64,
    pub expired: u64,
    pub evicted: u64,
}
pub fn snapshot() -> Snapshot {
    Snapshot {
        commands: COMMANDS.load(Ordering::Relaxed),
        connections: CONNECTIONS.load(Ordering::Relaxed),
        active: ACTIVE_CONNECTIONS.load(Ordering::Relaxed),
        hits: HITS.load(Ordering::Relaxed),
        misses: MISSES.load(Ordering::Relaxed),
        expired: EXPIRED.load(Ordering::Relaxed),
        evicted: EVICTED.load(Ordering::Relaxed),
    }
}
