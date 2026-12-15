//! SIGTERM / SIGINT / SIGHUP handling: the C helper (`src/signal_helper.c`,
//! linked into the server binary by `build.rs`) installs POSIX handlers that
//! create `/tmp/yasql-shutdown-<pid>`. The Rust accept loop polls that flag
//! file with safe `std::fs` calls and then runs the same graceful shutdown
//! path as `SHUTDOWN` (checkpoint, exit 0).
//!
//! No `unsafe` Rust code and no extra crate are needed for this.

use std::fs;
use std::path::PathBuf;

fn flag_path() -> PathBuf {
    PathBuf::from(format!("/tmp/yasql-shutdown-{}", std::process::id()))
}

/// True once a signal handler has created the shutdown flag file.
pub fn requested() -> bool {
    flag_path().exists()
}

/// Remove the shutdown flag file.
pub fn clear() {
    let _ = fs::remove_file(flag_path());
}

/// Remove any stale flag for this pid at startup.
pub fn install() -> std::io::Result<()> {
    clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_roundtrip() {
        clear();
        assert!(!requested());
        fs::write(flag_path(), b"1").unwrap();
        assert!(requested(), "flag file must signal shutdown");
        clear();
        assert!(!requested());
    }
}
