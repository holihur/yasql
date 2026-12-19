//! Crash-safe storage engine: append-only write-ahead log + snapshot.
//!
//! Layout of a data directory:
//!
//! * `snapshot.dat` — full state as of the last checkpoint (written atomically
//!   via `snapshot.tmp` + rename, then fsynced).
//! * `wal.log` — every mutation since that checkpoint, framed and checksummed.
//!
//! Guarantees:
//!
//! * A mutation is durable before it is acknowledged: the record is appended
//!   and `fsync`ed, then applied in memory. `kill -9` therefore never loses a
//!   committed row.
//! * A half-written tail record (torn write, crash mid-`write`) is detected by
//!   magic/length/CRC and truncated; the rest of the log still replays.
//! * Replay is idempotent: inserts carry explicit row ids and are written as
//!   absolute records, so applying the same log twice yields the same state.
//!
//! Concurrency: one `RwLock` around state + log. Reads never block each other;
//! writers serialise (single-writer semantics, matching the goal).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};

use crate::fast_state::FastState as State;
use yasql_storage_api::locks::{DbLockMode, LockManager};
use yasql_storage_api::{GapBound, KeyPart};
use yasql_storage_api::{
    table_not_found, Grant, IndexDef, InsertOutcome, RoutineDef, RowId, Storage, StorageKind,
    StoredRow, TableSchema, TableCommit, TriggerDef, UserDef, ViewDef,
};
use yasql_core::types::{Column, DataType, FkAction, ForeignKey, IsolationLevel, MysqlError, SqlResult, Value};

pub const WAL_NAME: &str = "wal.log";
pub const SNAPSHOT_NAME: &str = "snapshot.dat";
const SNAPSHOT_MAGIC: &[u8; 8] = b"YSNAP005";
const RECORD_MAGIC: [u8; 4] = *b"YWAL";
const FRAME_HEADER: usize = 12; // magic + len + crc
const MAX_RECORD: usize = 64 * 1024 * 1024;

fn io_err<E: std::fmt::Display>(e: E) -> MysqlError {
    MysqlError::new(1105, "HY000", format!("wal: {}", e))
}

fn corruption(msg: impl Into<String>) -> MysqlError {
    MysqlError::new(1105, "HY000", format!("wal: corrupt record: {}", msg.into()))
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// CRC-32 (IEEE 802.3), used to detect torn or bit-rotted records.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc = CRC32_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

// ---------------------------------------------------------------------------
// records
// ---------------------------------------------------------------------------

mod record;
mod engine_core;
mod commit;
mod storage;
mod persist;
mod storage_impl;

pub use record::WalRecord;
pub use engine_core::FastWalStorage;

#[cfg(test)]
mod tests;
