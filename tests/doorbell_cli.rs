#![cfg(unix)]
//! Built-binary tests for the doorbell commands' user-visible errors. The
//! production call site (`roster`/`send` -> `send_within` -> transport) must
//! print the same transport text as before the deadline existed, and the plain
//! timeout message after it, with the same exit status.

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// A listener that accepts one connection and never answers, so the command's
/// own deadline is the only way out. The accepted flag proves the server read
/// (accepted) the connection rather than leaving it queued.
fn silent_listener() -> (tempfile::TempDir, PathBuf, Arc<AtomicBool>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("silent.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let accepted = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&accepted);
    thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            flag.store(true, Ordering::SeqCst);
            thread::sleep(Duration::from_secs(20));
            drop(stream);
        }
    });
    (dir, path, accepted)
}

/// Runs the built binary with a token and the given socket, and returns the
/// exit code and stderr. A watchdog keeps a stalled command from hanging the
/// suite.
fn run(arguments: &[&str], socket: &Path) -> (Option<i32>, String) {
    let (code, _stdout, stderr) = run_full(arguments, socket);
    (code, stderr)
}

fn run_full(arguments: &[&str], socket: &Path) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crowded"));
    for variable in ["CROWDED_ROOM", "CROWDED_BIN", "CROWDED_SOCKET"] {
        command.env_remove(variable);
    }
    command
        .args(arguments)
        .env("CROWDED_TOKEN", "test-token")
        .env("CROWDED_SOCKET", socket)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the doorbell command must stay bounded"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status.code(), stdout, stderr)
}

#[test]
fn roster_prints_the_os_error_for_a_missing_socket() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.sock");
    let (code, stderr) = run(&["roster"], &missing);
    assert_eq!(code, Some(1));
    assert!(stderr.starts_with("Error: Os {"), "{stderr}");
    assert!(stderr.contains("No such file or directory"), "{stderr}");
    assert!(!stderr.contains("Transport("), "{stderr}");
}

#[test]
fn roster_times_out_against_an_accepting_silent_listener() {
    let (_dir, path, accepted) = silent_listener();
    let started = Instant::now();
    let (code, stderr) = run(&["roster"], &path);
    assert_eq!(code, Some(1));
    assert_eq!(
        stderr.trim(),
        "Error: Crowded did not answer within 10 seconds"
    );
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(16));
    assert!(
        accepted.load(Ordering::SeqCst),
        "the silent server must have accepted the connection"
    );
}

#[test]
fn send_timeout_tells_the_caller_not_to_resend() {
    let (_dir, path, _accepted) = silent_listener();
    let (code, stderr) = run(&["send", "2", "--", "hello"], &path);
    assert_eq!(code, Some(1));
    assert_eq!(
        stderr.trim(),
        "Error: Crowded did not answer within 10 seconds; the request may have been queued, do not resend"
    );
}

#[test]
fn held_prints_the_rows_the_doorbell_returns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("held.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["kind"], "held");
        assert_eq!(request["room"], 2);
        let answer = serde_json::json!({
            "ok": true,
            "status": "listed",
            "held": {
                "rows": [{
                    "room": 2,
                    "id": "held-id",
                    "status": "held",
                    "reason": "session pending after clear",
                    "age_ms": 7,
                    "hash": "a".repeat(64),
                }],
                "total": 1,
                "truncated": false,
            },
        });
        stream.write_all(format!("{answer}\n").as_bytes()).unwrap();
        stream.flush().unwrap();
    });

    let (code, stdout, stderr) = run_full(&["held", "2"], &path);
    server.join().unwrap();
    assert_eq!(code, Some(0), "{stderr}");
    let printed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(printed["status"], "listed");
    assert_eq!(printed["held"]["rows"][0]["id"], "held-id");
    assert_eq!(printed["held"]["rows"][0]["hash"], "a".repeat(64));
    assert_eq!(printed["held"]["truncated"], false);
}

#[test]
fn held_help_prints_the_freshness_wording_without_a_socket() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.sock");
    let (code, stdout, stderr) = run_full(&["held", "--help"], &missing);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.starts_with("usage: crowded held"), "{stdout}");
    assert!(stdout.contains("no hard bound"), "{stdout}");
    assert!(stdout.contains("last outbox reply"), "{stdout}");
}

#[test]
fn discard_sends_the_guard_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("discard.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let hash = "a".repeat(64);
    let hold = "b".repeat(64);
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["kind"], "discard");
        assert_eq!(request["room"], 2);
        assert_eq!(request["message"], "held-id");
        assert_eq!(request["hash"], "a".repeat(64));
        assert_eq!(request["hold_sha256"], "b".repeat(64));
        stream
            .write_all(b"{\"ok\":true,\"status\":\"discarded\"}\n")
            .unwrap();
        stream.flush().unwrap();
    });

    let (code, stdout, stderr) = run_full(
        &[
            "discard",
            "2",
            "held-id",
            "--hash",
            hash.as_str(),
            "--hold-sha256",
            hold.as_str(),
        ],
        &path,
    );
    server.join().unwrap();
    assert_eq!(code, Some(0), "{stderr}");
    let printed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(printed["status"], "discarded");
}
