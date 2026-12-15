//! SIGTERM / SIGINT / SIGHUP handling: the handler only stores an atomic flag,
//! the accept loop polls it and then runs the same graceful shutdown path as
//! `SHUTDOWN` (checkpoint, exit 0).
//!
//! The only `unsafe` in the project lives here, out of necessity: installing a
//! POSIX signal handler has no safe `std` equivalent. The handler is
//! async-signal-safe (one atomic store, no allocation, no locks), and the
//! disposition is installed once before the server starts accepting.
//!
//! `signal(2)` is declared directly instead of pulling in the `libc` crate:
//! the C runtime is always linked by std, and this keeps the dependency list
//! to the whitelist (`rustls`, `rustls-pemfile`).

use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;

type Sighandler = usize;
const SIG_ERR: Sighandler = usize::MAX;

extern "C" {
    // POSIX signal(2). On glibc this installs persistent BSD semantics
    // (handler stays installed and syscalls are restarted).
    fn signal(signum: i32, handler: Sighandler) -> Sighandler;
}

pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

pub fn clear() {
    REQUESTED.store(false, Ordering::SeqCst);
}

/// Install handlers for SIGTERM, SIGINT and SIGHUP. Call once, from the thread
/// that runs the accept loop.
pub fn install() -> std::io::Result<()> {
    // SAFETY: `handle` is an `extern "C" fn(i32)` that performs a single
    // atomic store (async-signal-safe, no allocation, no locks), and the
    // registration happens once before any connection can race with it.
    unsafe {
        for sig in [SIGTERM, SIGINT, SIGHUP] {
            if signal(sig, handle as extern "C" fn(i32) as Sighandler) == SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

extern "C" fn handle(_signal: i32) {
    // async-signal-safe
    REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_roundtrip() {
        clear();
        assert!(!requested());
        REQUESTED.store(true, Ordering::SeqCst);
        assert!(requested());
        clear();
    }

    #[test]
    fn handler_sets_the_flag() {
        clear();
        handle(SIGTERM);
        assert!(requested(), "handler must record the request");
        clear();
    }
}
