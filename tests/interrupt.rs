//! Ctrl-C / SIGTERM handling of the real binary (see `src/utils/interrupt.rs`). Lives outside the
//! unit-test binary on purpose: spawning processes concurrently with unit tests that bind and release
//! ports lets the child momentarily inherit those sockets and flakes the port-guard test.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};

/// `chainstate wipe` on a throwaway data dir blocks on its confirmation prompt without touching
/// docker or the network: a stand-in for any long-running step such as an archive extraction.
fn spawn_blocked_at_prompt(
    name: &str,
    ignore_sigint: bool,
) -> (Child, BufReader<ChildStdout>, PathBuf) {
    let data_dir =
        std::env::temp_dir().join(format!("stacksup-interrupt-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(data_dir.join("chainstate/stacks-node")).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_stacksup"));
    cmd.arg("--data-dir")
        .arg(&data_dir)
        .args(["chainstate", "wipe"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if ignore_sigint {
        // What `nohup`/`cmd &` in a non-interactive shell do before exec.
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
    // The prompt has no trailing newline; read until it shows up.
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
    (child, stdout, data_dir)
}

fn signal(child: &Child, sig: libc::c_int) {
    // SAFETY: plain kill(2) on our own child.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, sig) }, 0);
}

fn finish(mut child: Child, data_dir: PathBuf) -> (ExitStatus, String) {
    let status = child.wait().unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    // Interrupted before confirming, so nothing may have been deleted.
    assert!(data_dir.join("chainstate/stacks-node").exists());
    let _ = std::fs::remove_dir_all(&data_dir);
    (status, stderr)
}

#[test]
fn sigint_exits_130() {
    let (child, _stdout, dir) = spawn_blocked_at_prompt("int", false);
    signal(&child, libc::SIGINT);
    let (status, stderr) = finish(child, dir);
    // Exited through the handler rather than being killed by the default action, which is what
    // makes it work as PID 1 in the container.
    assert_eq!(status.signal(), None);
    assert_eq!(status.code(), Some(130));
    assert!(stderr.contains("Interrupted"), "{stderr}");
}

#[test]
fn sigterm_exits_143() {
    let (child, _stdout, dir) = spawn_blocked_at_prompt("term", false);
    signal(&child, libc::SIGTERM);
    let (status, _) = finish(child, dir);
    assert_eq!(status.code(), Some(143));
}

#[test]
fn sigint_ignored_at_startup_stays_ignored() {
    let (mut child, mut stdout, dir) = spawn_blocked_at_prompt("nohup", true);
    signal(&child, libc::SIGINT);
    // Still alive and still reading the prompt: decline it.
    child.stdin.take().unwrap().write_all(b"no\n").unwrap();
    let mut rest = String::new();
    stdout.read_line(&mut rest).unwrap();
    let (status, _) = finish(child, dir);
    assert!(rest.contains("Aborted"), "{rest}");
    assert_eq!(status.code(), Some(0));
}
