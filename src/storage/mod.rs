//! Plug-in storage facade.
//!
//! Shared storage contracts, MVCC state and WAL record codec live in
//! `yasql-storage-api`; each concrete engine lives in its own workspace crate
//! and the root crate only assembles/dispatches them.

#[cfg(any(feature = "storage-wal", feature = "storage-fast-wal"))]
use std::path::Path;
use std::sync::Arc;

use yasql_core::types::{MysqlError, SqlResult};


pub use yasql_storage_api::{
    dirty_view_conn, duplicate_error, key_part, needs_auto_value, set_dirty_view_conn, StorageKind,
    table_not_found, unique_key, validate_unique_state, value_i64, DbLockMode, Grant, IndexDef,
    InsertAck, InsertOutcome, KeyPart, RoutineDef, RowId, Storage, StoredRow, TableCommit,
    TableSchema, TriggerDef, UserDef, ViewDef,
};
pub use yasql_storage_api::{conformance, locks, state};

#[cfg(feature = "storage-memory")]
pub use yasql_storage_memory as memory;
#[cfg(feature = "storage-wal")]
pub use yasql_storage_wal as wal;
#[cfg(feature = "storage-fast-wal")]
pub use yasql_storage_fast as fast_wal;

#[cfg(feature = "storage-memory")]
pub use yasql_storage_memory::MemoryStorage;
#[cfg(feature = "storage-wal")]
pub use yasql_storage_wal::WalStorage;
#[cfg(feature = "storage-fast-wal")]
pub use yasql_storage_fast::FastWalStorage;

#[allow(dead_code)]
fn unsupported(engine: &str) -> MysqlError {
    MysqlError::new(
        1105,
        "HY000",
        format!("storage engine '{}' is not compiled into this binary", engine),
    )
}

fn open_memory() -> SqlResult<Arc<dyn Storage>> {
    #[cfg(feature = "storage-memory")]
    {
        Ok(Arc::new(yasql_storage_memory::MemoryStorage::new()))
    }
    #[cfg(not(feature = "storage-memory"))]
    {
        Err(unsupported("memory"))
    }
}

fn open_wal(data_dir: Option<&str>) -> SqlResult<Arc<dyn Storage>> {
    #[cfg(feature = "storage-wal")]
    {
        let dir = data_dir.unwrap_or("./data");
        let engine = yasql_storage_wal::WalStorage::open(Path::new(dir)).map_err(|e| {
            MysqlError::new(1105, "HY000", format!("cannot open wal storage at '{}': {}", dir, e))
        })?;
        Ok(Arc::new(engine))
    }
    #[cfg(not(feature = "storage-wal"))]
    {
        let _ = data_dir;
        Err(unsupported("wal"))
    }
}

fn open_fast_wal(data_dir: Option<&str>) -> SqlResult<Arc<dyn Storage>> {
    #[cfg(feature = "storage-fast-wal")]
    {
        let dir = data_dir.unwrap_or("./data");
        let engine = yasql_storage_fast::FastWalStorage::open(Path::new(dir)).map_err(|e| {
            MysqlError::new(
                1105,
                "HY000",
                format!("cannot open wal-fast storage at '{}': {}", dir, e),
            )
        })?;
        Ok(Arc::new(engine))
    }
    #[cfg(not(feature = "storage-fast-wal"))]
    {
        let _ = data_dir;
        Err(unsupported("wal-fast"))
    }
}

pub fn open(kind: StorageKind, data_dir: Option<&str>) -> SqlResult<Arc<dyn Storage>> {
    match kind {
        StorageKind::Memory => open_memory(),
        StorageKind::Wal => open_wal(data_dir),
        StorageKind::FastWal => open_fast_wal(data_dir),
    }
}

#[cfg(all(test, feature = "storage-wal"))]
mod wal_sql_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "storage-wal")]
    #[test]
    fn open_wal_engine_in_a_data_dir() {
        let dir = std::env::temp_dir().join(format!("yasql-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = open(StorageKind::Wal, Some(dir.to_str().unwrap())).expect("open wal");
        assert_eq!(storage.kind(), StorageKind::Wal);
        assert!(storage.list_tables().is_empty());
        drop(storage);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
