//! Per-key modification versions for Redis WATCH semantics.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchVersion {
    pub key: u64,
    pub db_epoch: u64,
    pub all_epoch: u64,
}

#[derive(Default)]
struct State {
    next: u64,
    keys: HashMap<(u32, Vec<u8>), u64>,
    db_epoch: [u64; 16],
    all_epoch: u64,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(State::default()))
}

fn tick(s: &mut State) -> u64 {
    s.next = s.next.wrapping_add(1).max(1);
    s.next
}

pub fn bump(db: u32, key: &[u8]) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let v = tick(&mut s);
    s.keys.insert((db, key.to_vec()), v);
}

pub fn bump_db(db: u32) {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let v = tick(&mut s);
    if (db as usize) < 16 { s.db_epoch[db as usize] = v; }
    // Flushing a DB invalidates all key histories in that DB too.
    s.keys.retain(|(d, _), _| *d != db);
}

pub fn bump_all() {
    let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
    let v = tick(&mut s);
    s.all_epoch = v;
    s.keys.clear();
    s.db_epoch = [0; 16];
}

pub fn snapshot(db: u32, key: &[u8]) -> WatchVersion {
    let s = state().lock().unwrap_or_else(|e| e.into_inner());
    WatchVersion {
        key: *s.keys.get(&(db, key.to_vec())).unwrap_or(&0),
        db_epoch: if (db as usize) < 16 { s.db_epoch[db as usize] } else { 0 },
        all_epoch: s.all_epoch,
    }
}
