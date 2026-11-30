//! Ctrl-C / SIGTERM handling of the real binary (see `src/utils/interrupt.rs`). Lives outside the
//! unit-test binary on purpose: spawning processes concurrently with unit tests that bind and release
//! ports lets the child momentarily inherit those sockets and flakes the port-guard test.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Set in CI so the PID-1 tests fail instead of skipping when user namespaces are unavailable.
const REQUIRE_PID1_ENV: &str = "STACKSUP_REQUIRE_PID1_TEST";

#[derive(Clone, Copy, PartialEq)]
enum Launch {
    Native,
    /// What `nohup` / `cmd &` in a non-interactive shell do before exec.
    NativeIgnoringSigint,
    /// PID 1 of a fresh PID namespace, like the container image's entrypoint.
    Pid1,
}

struct Blocked {
    child: Child,
    stdout: BufReader<ChildStdout>,
    data_dir: PathBuf,
    /// The stacksup process itself (under `unshare --fork` it's the launcher's child).
    target_pid: libc::pid_t,
}

/// `chainstate wipe` on a throwaway data dir blocks on its confirmation prompt without touching
/// docker or the network: a stand-in for any long-running step such as an archive extraction.
fn spawn_blocked_at_prompt(name: &str, launch: Launch) -> Blocked {
    let data_dir =
        std::env::temp_dir().join(format!("stacksup-interrupt-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(data_dir.join("chainstate/stacks-node")).unwrap();

    let bin = env!("CARGO_BIN_EXE_stacksup");
    let mut cmd = if launch == Launch::Pid1 {
        let mut c = Command::new("unshare");
        c.args(["--user", "--map-root-user", "--pid", "--fork", bin]);
        c
    } else {
        Command::new(bin)
    };
    cmd.arg("--data-dir")
        .arg(&data_dir)
        .args(["chainstate", "wipe"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if launch == Launch::NativeIgnoringSigint {
        // SAFETY: only the async-signal-safe `signal` between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_IGN);
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    // The prompt has no trailing newline; read until it shows up. By then handlers are installed.
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("Type 'yes'") {
        let mut byte = [0u8; 1];
        assert_eq!(
            stdout.read(&mut byte).unwrap(),
            1,
            "stacksup exited before prompting"
        );
        seen.push(byte[0]);
    }
    let target_pid = if launch == Launch::Pid1 {
        let id = child.id();
        std::fs::read_to_string(format!("/proc/{id}/task/{id}/children"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    } else {
        child.id() as libc::pid_t
    };
    Blocked {
        child,
        stdout,
        data_dir,
        target_pid,
    }
}

fn signal(b: &Blocked, sig: libc::c_int) {
    // SAFETY: plain kill(2) on our own (grand)child.
    assert_eq!(unsafe { libc::kill(b.target_pid, sig) }, 0);
}

fn finish(b: Blocked) -> ExitStatus {
    let Blocked {
        mut child,
        data_dir,
        ..
    } = b;
    // Bounded: a signal that gets ignored must fail the test, not hang it.
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(&data_dir);
            panic!("stacksup still running 10s after the signal");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Interrupted before confirming, so nothing may have been deleted.
    assert!(data_dir.join("chainstate/stacks-node").exists());
    let _ = std::fs::remove_dir_all(&data_dir);
    status
}

/// Can we become PID 1 of a new namespace without root? Not on macOS, and not where unprivileged
/// user namespaces are restricted (Ubuntu 24.04's AppArmor default, docker's seccomp profile).
fn pid1_available() -> bool {
    let ok = cfg!(target_os = "linux")
        && Command::new("unshare")
            .args(["--user", "--map-root-user", "--pid", "--fork", "true"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    if !ok {
        assert!(
            std::env::var_os(REQUIRE_PID1_ENV).is_none(),
            "{REQUIRE_PID1_ENV} is set but `unshare --user --pid` is unavailable"
        );
        eprintln!("skipping: unprivileged PID namespaces unavailable");
    }
    ok
}

#[test]
fn natively_sigint_still_kills_by_signal() {
    let b = spawn_blocked_at_prompt("int", Launch::Native);
    signal(&b, libc::SIGINT);
    // Default action, not an exit code: shells rely on it to abort `a; b` on Ctrl-C.
    assert_eq!(finish(b).signal(), Some(libc::SIGINT));
}

#[test]
fn natively_sigterm_still_kills_by_signal() {
    let b = spawn_blocked_at_prompt("term", Launch::Native);
    signal(&b, libc::SIGTERM);
    assert_eq!(finish(b).signal(), Some(libc::SIGTERM));
}

#[test]
fn sigint_ignored_at_startup_stays_ignored() {
    let mut b = spawn_blocked_at_prompt("nohup", Launch::NativeIgnoringSigint);
    signal(&b, libc::SIGINT);
    // Still alive and still reading the prompt: decline it.
    b.child.stdin.take().unwrap().write_all(b"no\n").unwrap();
    let mut rest = String::new();
    b.stdout.read_line(&mut rest).unwrap();
    assert!(rest.contains("Aborted"), "{rest}");
    assert_eq!(finish(b).code(), Some(0));
}

#[test]
fn as_pid1_sigint_exits_130() {
    if !pid1_available() {
        return;
    }
    let b = spawn_blocked_at_prompt("pid1-int", Launch::Pid1);
    signal(&b, libc::SIGINT);
    // Without the handler PID 1 ignores SIGINT and keeps running.
    assert_eq!(finish(b).code(), Some(130));
}

#[test]
fn as_pid1_sigterm_exits_143() {
    if !pid1_available() {
        return;
    }
    let b = spawn_blocked_at_prompt("pid1-term", Launch::Pid1);
    signal(&b, libc::SIGTERM);
    assert_eq!(finish(b).code(), Some(143));
}
