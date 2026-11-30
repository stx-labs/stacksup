//! Exit on Ctrl-C / SIGTERM even when stacksup runs as PID 1.
//!
//! In the container image stacksup is PID 1, and the kernel never applies the default "terminate"
//! action to PID 1: without a handler, Ctrl-C is silently ignored (a long archive extraction just
//! redraws its progress bar and keeps going) and `docker stop` waits out its SIGKILL timeout.
//! Natively this matches the default behavior. Everything interruptible is resumable: downloads
//! keep their `.partial`, and restores re-extract into a fresh temp dir.
//!
//! Signals that were already ignored at startup stay ignored, so `nohup stacksup ... &` and
//! background jobs in scripts behave as before. SIGHUP is never touched (nohup relies on it).

/// Install the handlers. Call once, first thing in `main`.
pub fn install() {
    #[cfg(unix)]
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: plain sigaction calls with zero-initialized structs; the handler only calls the
        // async-signal-safe `write` and `_exit`.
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

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    // Leading newline: don't leave the message glued to a progress bar line.
    const MSG: &[u8] = b"\nInterrupted\n";
    // SAFETY: both are async-signal-safe.
    unsafe {
        libc::write(libc::STDERR_FILENO, MSG.as_ptr().cast(), MSG.len());
        libc::_exit(128 + sig);
    }
}

// Tested against the real binary in tests/interrupt.rs.
