//! Exit on Ctrl-C / SIGTERM when stacksup runs as PID 1.
//!
//! In the container image stacksup is PID 1, and the kernel never applies the default "terminate"
//! action to PID 1: without a handler, Ctrl-C is silently ignored (a long archive extraction just
//! redraws its progress bar and keeps going) and `docker stop` waits out its SIGKILL timeout.
//! Everything interruptible is resumable: downloads keep their `.partial`, and restores re-extract
//! into a fresh temp dir.
//!
//! Anywhere else nothing is installed: the default action terminates by the signal itself, which
//! shells rely on (bash aborts `stacksup chainstate download; stacksup start` on Ctrl-C only when
//! the child died *by* SIGINT, not when it exited 130).
//!
//! Signals already ignored at startup stay ignored. SIGHUP is never touched (nohup relies on it).

/// Install the handlers when running as PID 1. Call once, first thing in `main`.
pub fn install() {
    #[cfg(unix)]
    if std::process::id() == 1 {
        install_exit_handlers();
    }
}

#[cfg(unix)]
fn install_exit_handlers() {
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: plain sigaction calls with zero-initialized structs; the handler only calls the
        // async-signal-safe `_exit`.
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut current) != 0
                || current.sa_sigaction == libc::SIG_IGN
            {
                continue;
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
}

/// Exits immediately with the conventional 128+signal code. Deliberately prints nothing: a write
/// to a stderr pipe nobody drains blocks forever, which would bring back the unkillable process.
#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    // SAFETY: async-signal-safe, never returns.
    unsafe { libc::_exit(128 + sig) }
}

// Tested against the real binary in tests/interrupt.rs.
