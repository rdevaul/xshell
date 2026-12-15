use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use xshell_audit::{AUDIT_PROTOCOL_VERSION, AuditClient, AuditEvent, ServerResponse, verify_log};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn daemon_rejects_the_previous_protocol_during_handshake() {
    let temp = TempDir::new().unwrap();
    let directory = temp.path().join("logs");
    let socket = temp.path().join("audit.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshell-auditd"))
        .args(["--directory"])
        .arg(&directory)
        .args(["--socket"])
        .arg(&socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = ChildGuard(child);

    let mut stream = (0..100)
        .find_map(|_| match UnixStream::connect(&socket) {
            Ok(stream) => Some(stream),
            Err(_) => {
                thread::sleep(Duration::from_millis(10));
                None
            }
        })
        .unwrap_or_else(|| panic!("audit daemon did not become ready at {}", socket.display()));
    writeln!(
        stream,
        "{{\"request\":\"open\",\"protocol_version\":{},\"client_version\":\"old\"}}",
        AUDIT_PROTOCOL_VERSION - 1
    )
    .unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    assert!(matches!(
        serde_json::from_str::<ServerResponse>(&response).unwrap(),
        ServerResponse::Error { .. }
    ));
}

#[test]
fn daemon_accepts_a_session_and_produces_a_verifiable_log() {
    let temp = TempDir::new().unwrap();
    let directory = temp.path().join("logs");
    let socket = temp.path().join("audit.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshell-auditd"))
        .args(["--directory"])
        .arg(&directory)
        .args(["--socket"])
        .arg(&socket)
        .args(["--checkpoint-interval", "2"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = ChildGuard(child);

    for _ in 0..40 {
        if socket.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(socket.exists(), "audit daemon did not create its socket");

    let mut client = AuditClient::connect(&socket, "test-client").unwrap();
    let session_id = client.session_id().to_owned();
    client
        .append(AuditEvent::Input {
            route: "shell".into(),
            text: "$true".into(),
            images: Vec::new(),
        })
        .unwrap();
    let checkpoint = client.close().unwrap();
    assert!(checkpoint.body.final_checkpoint);

    let report = verify_log(
        &directory
            .join("sessions")
            .join(format!("{session_id}.jsonl")),
        &directory.join("signing-key.pub"),
    )
    .unwrap();
    assert_eq!(report.records, 1);
    assert!(report.final_checkpoint);
}

#[test]
fn probe_checks_audit_writes_without_replacing_the_listener() {
    let temp = TempDir::new().unwrap();
    let directory = temp.path().join("logs");
    let socket = temp.path().join("audit.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshell-auditd"))
        .arg("--directory")
        .arg(&directory)
        .arg("--socket")
        .arg(&socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = ChildGuard(child);
    for _ in 0..100 {
        if UnixStream::connect(&socket).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let status = Command::new(env!("CARGO_BIN_EXE_xshell-auditd"))
        .arg("--socket")
        .arg(&socket)
        .arg("--probe")
        .status()
        .unwrap();
    assert!(status.success());
    let logs = std::fs::read_dir(directory.join("sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(logs.len(), 1);
    let report = verify_log(&logs[0], &directory.join("signing-key.pub")).unwrap();
    assert_eq!(report.records, 0);
    assert!(report.final_checkpoint);
    AuditClient::connect(&socket, "after-probe")
        .unwrap()
        .close()
        .unwrap();
}

#[test]
fn probe_fails_for_an_unavailable_service() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("missing.sock");
    let output = Command::new(env!("CARGO_BIN_EXE_xshell-auditd"))
        .arg("--socket")
        .arg(&socket)
        .arg("--probe")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!socket.exists());
}

#[test]
fn probe_times_out_when_the_service_stops_replying() {
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("hung.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (finished, wait) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (_connection, _) = listener.accept().unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(5));
    });
    let started = std::time::Instant::now();
    let result = AuditClient::probe(&socket, "test");
    let elapsed = started.elapsed();
    finished.send(()).unwrap();
    server.join().unwrap();
    assert!(result.is_err());
    assert!(elapsed < Duration::from_secs(4));
}

/// Start the service with `extra` flags and wait until it listens.
fn start_service(temp: &TempDir, extra: &[&str]) -> (ChildGuard, std::path::PathBuf) {
    let socket = temp.path().join("audit.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshell-auditd"))
        .args(["--directory"])
        .arg(temp.path().join("logs"))
        .args(["--socket"])
        .arg(&socket)
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = ChildGuard(child);
    for _ in 0..400 {
        if UnixStream::connect(&socket).is_ok() {
            return (guard, socket);
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("audit daemon did not become ready at {}", socket.display());
}

/// Connect and send an open request; return the stream and the reply.
fn open_session(socket: &std::path::Path) -> (UnixStream, ServerResponse) {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    // A refused connection may be closed before the request is written.
    let _ = writeln!(
        stream,
        "{{\"request\":\"open\",\"protocol_version\":{AUDIT_PROTOCOL_VERSION},\"client_version\":\"test\"}}"
    );
    let mut response = String::new();
    BufReader::new(stream.try_clone().unwrap())
        .read_line(&mut response)
        .unwrap();
    (stream, serde_json::from_str(&response).unwrap())
}

/// Whether the service closes `stream` within a few seconds.
fn closed_by_service(stream: &mut UnixStream) -> bool {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    matches!(std::io::Read::read(stream, &mut [0; 1]), Ok(0))
}

#[test]
fn f36_one_user_cannot_hold_more_than_its_share_of_connections() {
    let temp = TempDir::new().unwrap();
    let (_guard, socket) = start_service(&temp, &["--max-connections-per-user", "2"]);
    // The readiness probes have gone; give their places time to be freed.
    thread::sleep(Duration::from_millis(200));

    let (first, opened) = open_session(&socket);
    assert!(
        matches!(opened, ServerResponse::Opened { .. }),
        "{opened:?}"
    );
    // A connection counts from the moment it is accepted, open or not.
    let idle = UnixStream::connect(&socket).unwrap();
    let (_refused, reply) = open_session(&socket);
    let ServerResponse::Error { message } = reply else {
        panic!("a third connection was served: {reply:?}");
    };
    assert!(message.contains("limit of connections"), "{message}");

    // A place is given back when its connection goes.
    drop(idle);
    drop(first);
    let served = (0..100).any(|_| {
        thread::sleep(Duration::from_millis(50));
        matches!(open_session(&socket).1, ServerResponse::Opened { .. })
    });
    assert!(served, "the places were not given back");
}

#[test]
fn f36_a_connection_that_does_not_open_a_session_is_dropped() {
    let temp = TempDir::new().unwrap();
    let (_guard, socket) = start_service(&temp, &["--open-timeout-ms", "300"]);

    // Silent.
    let mut silent = UnixStream::connect(&socket).unwrap();
    assert!(closed_by_service(&mut silent));

    // A request sent a byte at a time does not stretch the deadline.
    let mut slow = UnixStream::connect(&socket).unwrap();
    let started = std::time::Instant::now();
    let mut dropped = false;
    while started.elapsed() < Duration::from_secs(10) {
        if slow.write_all(b"{").is_err() {
            dropped = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(dropped, "a slow open request kept its connection");

    // An open session is not subject to the deadline.
    let (mut open, opened) = open_session(&socket);
    assert!(
        matches!(opened, ServerResponse::Opened { .. }),
        "{opened:?}"
    );
    thread::sleep(Duration::from_millis(900));
    writeln!(open, "{{\"request\":\"close\"}}").unwrap();
    let mut response = String::new();
    BufReader::new(open).read_line(&mut response).unwrap();
    assert!(
        matches!(
            serde_json::from_str::<ServerResponse>(&response).unwrap(),
            ServerResponse::Closed { .. }
        ),
        "{response}"
    );
}

#[test]
fn f36_only_listed_users_are_served_when_a_list_is_given() {
    // SAFETY: getuid(2) has no preconditions.
    let me = unsafe { libc::getuid() };
    let temp = TempDir::new().unwrap();
    let (_guard, socket) = start_service(&temp, &["--allow-uid", &(me + 1).to_string()]);
    let (_stream, reply) = open_session(&socket);
    let ServerResponse::Error { message } = reply else {
        panic!("an unlisted user was served: {reply:?}");
    };
    assert!(message.contains("may not use"), "{message}");
    drop(_guard);

    let temp = TempDir::new().unwrap();
    let (_guard, socket) = start_service(&temp, &["--allow-uid", &me.to_string()]);
    let (_stream, reply) = open_session(&socket);
    assert!(matches!(reply, ServerResponse::Opened { .. }), "{reply:?}");
}
