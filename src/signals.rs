//! SIGTERM / SIGINT handling: the handler only stores an atomic flag, the
//! accept loop polls it and then runs the same graceful shutdown path as
//! `SHUTDOWN` (checkpoint, exit 0).
//!
//! The only `unsafe` in the project lives here, out of necessity: installing a
//! POSIX signal handler has no safe `std` equivalent. The handler is
//! async-signal-safe (one atomic store, no allocation, no locks), and the
//! disposition is installed once before the server starts accepting.

use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

pub fn clear() {
    REQUESTED.store(false, Ordering::SeqCst);
}

/// Install handlers for SIGTERM, SIGINT and SIGHUP. Call once, from the thread
/// that runs the accept loop.
pub fn install() -> std::io::Result<()> {
    // SAFETY: `handle` performs a single atomic store, which is
    // async-signal-safe. The sigaction struct is zeroed (valid empty mask) and
    // the call happens before the server is exposed, so no racing access to
    // the handler table can occur.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

extern "C" fn handle(_signal: libc::c_int) {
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
        handle(libc::SIGTERM);
        assert!(requested(), "handler must record the request");
        clear();
    }
}
