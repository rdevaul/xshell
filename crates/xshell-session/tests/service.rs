use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use xshell_core::ChatMessage;
use xshell_execution::{ApprovalDecision, ApprovalPolicy, ExecutionEvent};
mod common;

use common::{connect_when_ready, serve_sse, serve_sse_recording, sse_text, sse_tool_call};
use xshell_session::{
    AttachmentRole, ClientPtyFrame, ClientRequest, IsolatedShell, MIN_SESSION_PROTOCOL_VERSION,
    ModelBinding, PersistenceMode, PtySize, PtyStreamClient, SESSION_PROTOCOL_VERSION,
    ServerPtyFrame, ServerResponse, SessionActivity, SessionClient, SessionCreation,
    SessionEventKind, ShellContainment, ShellNetwork, SubagentBindings, TurnInput, Visibility,
    read_server_frame, write_client_frame,
};

/// Limits for a turn whose provider failure is the thing under test: the
/// failure ends the turn at once instead of being retried.
fn without_provider_retries() -> Option<xshell_execution::TurnLimits> {
    Some(xshell_execution::TurnLimits {
        provider_retries: 0,
        ..xshell_execution::TurnLimits::default()
    })
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn model(name: &str) -> ModelBinding {
    ModelBinding {
        profile_name: Some(name.into()),
        provider: "ollama".into(),
        model: "qwen3:8b".into(),
        base_url: "http://127.0.0.1:11434".into(),
        api_key_env: None,
        api_key_command: false,
        max_history_bytes: None,
        context_tokens: None,
        reserve_output_tokens: None,
        vision: false,
        max_images: None,
        anthropic: Default::default(),
        openai: Default::default(),
        think: None,
        subagents: None,
    }
}

fn terminate_daemon(daemon: &mut Daemon) {
    // SAFETY: kill(2) has no memory-safety preconditions; the daemon child has not been reaped.
    let result = unsafe { libc::kill(daemon.0.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(result, 0, "could not send SIGTERM to xshelld");
    assert!(
        daemon.0.wait().unwrap().success(),
        "xshelld did not shut down cleanly"
    );
}

fn wait_for_path(path: &Path) {
    for _ in 0..200 {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {}", path.display());
}

/// Waits until a shell's `echo $$ > path` has finished writing and returns the PID.
///
/// The redirection creates (and truncates) the file before `echo` writes to it, so the path can
/// exist while still empty. Only a newline-terminated line is a complete PID.
fn wait_for_pid(path: &Path) -> i32 {
    for _ in 0..200 {
        if let Ok(contents) = std::fs::read_to_string(path)
            && let Some(line) = contents.strip_suffix('\n')
        {
            return line
                .trim()
                .parse()
                .unwrap_or_else(|error| panic!("{} holds {line:?}: {error}", path.display()));
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for a PID in {}", path.display());
}

#[test]
fn the_handshake_agrees_on_the_newest_version_both_sides_speak() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // Open a connection as a client speaking `min..=max` (`None`: a client
    // that names only `max`), and return the version agreed, or the refusal.
    let open = |min: Option<u32>, max: u32| -> Result<u32, String> {
        let mut stream = (0..100)
            .find_map(|_| match UnixStream::connect(&socket) {
                Ok(stream) => Some(stream),
                Err(_) => {
                    thread::sleep(Duration::from_millis(10));
                    None
                }
            })
            .unwrap_or_else(|| panic!("xshelld did not become ready at {}", socket.display()));
        let mut request = serde_json::json!({
            "request": "open", "protocol_version": max, "client_version": "other",
        });
        if let Some(min) = min {
            request["min_protocol_version"] = min.into();
        }
        writeln!(stream, "{request}").unwrap();
        stream.flush().unwrap();
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).unwrap();
        match serde_json::from_str::<ServerResponse>(&response).unwrap() {
            ServerResponse::Opened {
                protocol_version, ..
            } => Ok(protocol_version),
            ServerResponse::Error { code, message } => {
                assert_eq!(code, "protocol_version", "{message}");
                Err(message)
            }
            other => panic!("unexpected answer to open: {other:?}"),
        }
    };
    let (oldest, newest) = (MIN_SESSION_PROTOCOL_VERSION, SESSION_PROTOCOL_VERSION);

    // The same build.
    assert_eq!(open(Some(oldest), newest), Ok(newest));
    // An older client that names only its own version is served in it.
    assert_eq!(open(None, oldest), Ok(oldest));
    // A newer client that still speaks this daemon's version comes down.
    assert_eq!(open(Some(newest), newest + 5), Ok(newest));
    assert_eq!(open(Some(1), newest + 5), Ok(newest));
    // A client whose newest is within the daemon's range is served in it.
    assert_eq!(open(Some(1), oldest), Ok(oldest));

    // Too old, with or without a range.
    let refusal = open(None, oldest - 1).unwrap_err();
    assert!(
        refusal.contains(&format!("client speaks session protocol {}", oldest - 1))
            && refusal.contains(&format!("speaks {oldest} to {newest}")),
        "{refusal}"
    );
    assert!(open(Some(1), oldest - 1).is_err());
    // Too new: its oldest is past this daemon's newest.
    let refusal = open(Some(newest + 1), newest + 5).unwrap_err();
    assert!(
        refusal.contains(&format!(
            "session protocols {} to {}",
            newest + 1,
            newest + 5
        )),
        "{refusal}"
    );
    // A newer client that names no range speaks only that version.
    assert!(open(None, newest + 1).is_err());
    // A range written backwards is refused, not read as its upper end.
    assert!(open(Some(newest), oldest - 1).is_err());
}

fn wait_for_audit_service(socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(mut client) = xshell_audit::AuditClient::connect(socket, "test") {
            client
                .append(xshell_audit::AuditEvent::SessionEnded {
                    reason: "readiness probe".into(),
                })
                .unwrap();
            client.close().unwrap();
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("audit daemon did not become ready at {}", socket.display());
}

fn spawn_pty_proxy(
    state: &Path,
    socket: &Path,
    ticket: &str,
) -> (
    Child,
    std::process::ChildStdin,
    BufReader<std::process::ChildStdout>,
) {
    let mut proxy = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .arg("serve-pty-stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = proxy.stdin.take().unwrap();
    let output = BufReader::new(proxy.stdout.take().unwrap());
    writeln!(input, "{ticket}").unwrap();
    input.flush().unwrap();
    (proxy, input, output)
}

#[test]
fn terminal_stream_detaches_and_reattaches_without_stopping_job() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .args(["--host-alias", "test-host", "--user", "tester"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut owner = connect_when_ready(&socket);
    let session = owner
        .create(SessionCreation {
            name: "persistent-terminal".into(),
            model: model("local"),
            cwd: temporary.path().to_owned(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let size = PtySize {
        rows: 24,
        columns: 80,
    };
    let ticket = owner
        .pty_start(
            session.descriptor.id.clone(),
            "printf ready; read value; printf 'done:%s' \"$value\"".into(),
            size,
            Some("xterm-256color".into()),
        )
        .unwrap();
    owner
        .update(
            session.descriptor.id.clone(),
            model("local"),
            temporary.path().to_owned(),
            Vec::new(),
        )
        .expect("an unchanged update should be idempotent while the terminal is running");
    assert!(
        owner
            .update(
                session.descriptor.id.clone(),
                model("local"),
                temporary.path().to_owned(),
                vec![ChatMessage::user("state replacement")],
            )
            .is_err(),
        "a state-changing update must remain blocked while the terminal is running"
    );
    let (mut first_proxy, mut first_input, mut first_output) =
        spawn_pty_proxy(&state, &socket, &ticket.ticket);
    assert_eq!(
        read_server_frame(&mut first_output).unwrap(),
        ServerPtyFrame::Ready
    );
    let cursor = loop {
        if let ServerPtyFrame::Output { offset, bytes } =
            read_server_frame(&mut first_output).unwrap()
        {
            assert!(String::from_utf8_lossy(&bytes).contains("ready"));
            break offset + bytes.len() as u64;
        }
    };
    write_client_frame(&mut first_input, &ClientPtyFrame::Close).unwrap();
    assert_eq!(
        read_server_frame(&mut first_output).unwrap(),
        ServerPtyFrame::Detached
    );
    drop(first_input);
    assert!(first_proxy.wait().unwrap().success());

    let descriptor = owner
        .list()
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == session.descriptor.id)
        .unwrap();
    assert!(matches!(
        descriptor.activity,
        SessionActivity::InteractiveProcess {
            attached: false,
            ..
        }
    ));
    let ticket = owner
        .pty_attach(session.descriptor.id, Some(cursor))
        .unwrap();
    let (mut second_proxy, mut second_input, mut second_output) =
        spawn_pty_proxy(&state, &socket, &ticket.ticket);
    assert_eq!(
        read_server_frame(&mut second_output).unwrap(),
        ServerPtyFrame::Ready
    );
    write_client_frame(
        &mut second_input,
        &ClientPtyFrame::Input(b"reattached\n".to_vec()),
    )
    .unwrap();
    let mut replay = Vec::new();
    loop {
        match read_server_frame(&mut second_output).unwrap() {
            ServerPtyFrame::Exit(_) => break,
            ServerPtyFrame::Output { bytes, .. } => replay.extend(bytes),
            frame => panic!("unexpected reattached PTY frame: {frame:?}"),
        }
    }
    assert!(String::from_utf8_lossy(&replay).contains("done:reattached"));
    drop(second_input);
    assert!(second_proxy.wait().unwrap().success());
}

#[test]
fn creating_a_session_preserves_the_previous_sessions_interactive_process() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .args(["--host-alias", "test-host", "--user", "tester"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut owner = connect_when_ready(&socket);
    let first = owner
        .create(SessionCreation {
            name: "emacs".into(),
            model: model("local"),
            cwd: temporary.path().to_owned(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test prompt")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    owner
        .pty_start(
            first.descriptor.id.clone(),
            "sleep 60".into(),
            PtySize {
                rows: 24,
                columns: 80,
            },
            Some("xterm-256color".into()),
        )
        .unwrap();

    let second = owner
        .create(SessionCreation {
            name: "additional-work".into(),
            model: first.descriptor.model.clone(),
            cwd: first.descriptor.cwd.clone(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test prompt")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    assert_eq!(second.descriptor.name, "additional-work");
    let first_in_catalog = owner
        .list()
        .unwrap()
        .into_iter()
        .find(|session| session.id == first.descriptor.id)
        .unwrap();
    assert!(matches!(
        first_in_catalog.activity,
        SessionActivity::InteractiveProcess { .. }
    ));

    owner.switch(first.descriptor.id.clone()).unwrap();
    owner
        .pty_attach(first.descriptor.id.clone(), None)
        .expect("the original interactive process should remain attachable");
    owner.pty_close(first.descriptor.id).unwrap();
}

#[test]
fn unauthorized_close_does_not_terminate_another_clients_process() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut owner = connect_when_ready(&socket);
    let session = owner
        .create(SessionCreation {
            name: "owned-terminal".into(),
            model: model("local"),
            cwd: temporary.path().to_owned(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    owner
        .pty_start(
            session.descriptor.id.clone(),
            "sleep 60".into(),
            PtySize {
                rows: 24,
                columns: 80,
            },
            Some("xterm-256color".into()),
        )
        .unwrap();

    let mut other = connect_when_ready(&socket);
    let error = other.close(Some("owned-terminal".into())).unwrap_err();
    assert!(error.to_string().contains("controlled by another client"));
    assert!(matches!(
        owner
            .list()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == session.descriptor.id)
            .unwrap()
            .activity,
        SessionActivity::InteractiveProcess { .. }
    ));
    owner
        .pty_attach(session.descriptor.id.clone(), None)
        .expect("the owning client should still be able to attach the process");
    owner.pty_close(session.descriptor.id).unwrap();
}

#[test]
fn dedicated_pty_stdio_transport_claims_ticket_and_streams_binary_frames() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .args(["--host-alias", "test-host", "--user", "tester"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut owner = connect_when_ready(&socket);
    let session = owner
        .create(SessionCreation {
            name: "duplex".into(),
            model: model("local"),
            cwd: temporary.path().to_owned(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let size = PtySize {
        rows: 37,
        columns: 109,
    };
    let ticket = owner
        .pty_start(
            session.descriptor.id,
            "read value; printf 'duplex:%s\\n' \"$value\"; stty size".into(),
            size,
            Some("xterm-256color".into()),
        )
        .unwrap();

    let mut proxy = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .arg("serve-pty-stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = proxy.stdin.take().unwrap();
    let mut output = BufReader::new(proxy.stdout.take().unwrap());
    writeln!(input, "{}", ticket.ticket).unwrap();
    input.flush().unwrap();
    assert_eq!(
        read_server_frame(&mut output).unwrap(),
        ServerPtyFrame::Ready
    );
    write_client_frame(&mut input, &ClientPtyFrame::Resize(size)).unwrap();
    write_client_frame(&mut input, &ClientPtyFrame::Input(b"fabric\n".to_vec())).unwrap();

    let mut bytes = Vec::new();
    let status = loop {
        match read_server_frame(&mut output).unwrap() {
            ServerPtyFrame::Output {
                offset: _,
                bytes: chunk,
            } => bytes.extend(chunk),
            ServerPtyFrame::Exit(status) => break status,
            ServerPtyFrame::Error(message) => panic!("PTY stream failed: {message}"),
            ServerPtyFrame::Ready => panic!("duplicate ready frame"),
            ServerPtyFrame::Detached => panic!("unexpected detach frame"),
        }
    };
    assert_eq!(status, "exit status: 0");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("duplex:fabric"));
    assert!(text.contains("37 109"));
    drop(input);
    assert!(proxy.wait().unwrap().success());
}

#[test]
fn f27_local_pty_stream_claims_its_ticket_with_the_control_token() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .args(["--host-alias", "test-host", "--user", "tester"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut owner = connect_when_ready(&socket);
    let session = owner
        .create(SessionCreation {
            name: "local-pty".into(),
            model: model("local"),
            cwd: temporary.path().to_owned(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let ticket = owner
        .pty_start(
            session.descriptor.id.clone(),
            "sleep 30".into(),
            PtySize {
                rows: 24,
                columns: 80,
            },
            None,
        )
        .unwrap();

    // The interactive client's own path to a screen-mode program: a second
    // local connection, which must authenticate like the first.
    let stream = PtyStreamClient::connect_local(&socket, &ticket.ticket, ticket.replay_from);
    assert!(stream.is_ok(), "{:#}", stream.err().unwrap());
    drop(stream);
    owner.pty_close(session.descriptor.id).unwrap();
}

fn send_request(writer: &mut impl Write, request: &ClientRequest) {
    serde_json::to_writer(&mut *writer, request).unwrap();
    writer.write_all(b"\n").unwrap();
    writer.flush().unwrap();
}

fn receive_response(reader: &mut impl BufRead) -> ServerResponse {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn daemon_preserves_and_switches_named_sessions() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .args(["--host-alias", "test-host", "--user", "tester"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);

    let mut client = connect_when_ready(&socket);
    let bees = client
        .create(SessionCreation {
            name: "bees".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("be helpful")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    client
        .update(
            bees.descriptor.id.clone(),
            model("local"),
            temporary.path().into(),
            vec![ChatMessage::user("research bees")],
        )
        .unwrap();

    let robot = client
        .create(SessionCreation {
            name: "ornithopter".into(),
            model: model("router"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::HostOnly,
            history: vec![ChatMessage::user("design a robot")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    assert_eq!(client.list().unwrap().len(), 2);
    assert_eq!(robot.descriptor.name, "ornithopter");

    let restored = client.switch("bees".into()).unwrap();
    assert_eq!(restored.history, vec![ChatMessage::user("research bees")]);
    client.detach().unwrap();
    drop(client);

    let mut reconnected = connect_when_ready(&socket);
    let restored = reconnected.attach("ornithopter".into()).unwrap();
    assert_eq!(restored.history, vec![ChatMessage::user("design a robot")]);
    reconnected.close(None).unwrap();
    assert_eq!(reconnected.list().unwrap().len(), 1);
}

#[test]
fn stdio_transport_proxies_protocol_to_running_daemon() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .args(["--host-alias", "remote-test", "--user", "tester"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut readiness = connect_when_ready(&socket);
    std::fs::write(temporary.path().join("remote-file.txt"), "test").unwrap();
    std::fs::write(temporary.path().join("remote-view.md"), "# Remote\n").unwrap();
    let shared = readiness
        .create(SessionCreation {
            name: "shared".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let private = readiness
        .create(SessionCreation {
            name: "private".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::HostOnly,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    drop(readiness);

    let mut proxy = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .args([
            "serve-stdio",
            "--no-user-config",
            "--socket",
            socket.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut writer = proxy.stdin.take().unwrap();
    let mut reader = BufReader::new(proxy.stdout.take().unwrap());
    send_request(&mut writer, &ClientRequest::open("stdio-test"));
    match receive_response(&mut reader) {
        ServerResponse::Opened {
            protocol_version,
            host_alias,
            ..
        } => {
            assert_eq!(protocol_version, SESSION_PROTOCOL_VERSION);
            assert_eq!(host_alias, "remote-test");
        }
        response => panic!("unexpected open response: {response:?}"),
    }
    send_request(&mut writer, &ClientRequest::List);
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::Catalog { sessions }
            if sessions.len() == 1 && sessions[0].name == "shared"
    ));
    send_request(
        &mut writer,
        &ClientRequest::Attach {
            selector: "private".into(),
            role: AttachmentRole::Owner,
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::Error { code, .. } if code == "remote_session_not_visible"
    ));
    send_request(
        &mut writer,
        &ClientRequest::PtyStart {
            session_id: private.descriptor.id.clone(),
            command: "printf private".into(),
            size: PtySize {
                rows: 24,
                columns: 80,
            },
            terminal_type: Some("xterm-256color".into()),
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::Error { code, .. } if code == "remote_session_not_visible"
    ));
    send_request(
        &mut writer,
        &ClientRequest::PtyClose {
            session_id: private.descriptor.id.clone(),
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::Error { code, .. } if code == "remote_session_not_visible"
    ));
    send_request(
        &mut writer,
        &ClientRequest::ViewSource {
            session_id: private.descriptor.id.clone(),
            path: "remote-view.md".into(),
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::Error { code, .. } if code == "remote_session_not_visible"
    ));
    send_request(
        &mut writer,
        &ClientRequest::Attach {
            selector: "shared".into(),
            role: AttachmentRole::Owner,
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::Attached { session, .. } if session.descriptor.id == shared.descriptor.id
    ));
    send_request(
        &mut writer,
        &ClientRequest::ViewSource {
            session_id: shared.descriptor.id.clone(),
            path: "remote-view.md".into(),
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::ViewSource { resource }
            if resource.content == "# Remote\n"
                && resource.media_type == "text/markdown"
                && resource.sha256.len() == 64
    ));
    let size = PtySize {
        rows: 31,
        columns: 101,
    };
    send_request(
        &mut writer,
        &ClientRequest::PtyStart {
            session_id: shared.descriptor.id.clone(),
            command: "read value; printf 'pty:%s\\n' \"$value\"; stty size".into(),
            size,
            terminal_type: Some("xterm-256color".into()),
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::PtyStarted { .. }
    ));
    send_request(&mut writer, &ClientRequest::List);
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::Catalog { sessions }
            if sessions.iter().any(|session| {
                session.id == shared.descriptor.id
                    && matches!(
                        session.activity,
                        SessionActivity::InteractiveProcess { .. }
                    )
            })
    ));
    send_request(
        &mut writer,
        &ClientRequest::PtyClose {
            session_id: shared.descriptor.id.clone(),
        },
    );
    assert_eq!(receive_response(&mut reader), ServerResponse::PtyClosed);
    send_request(
        &mut writer,
        &ClientRequest::CompleteShell {
            session_id: shared.descriptor.id.clone(),
            line: "$cat remote".into(),
            cursor: 11,
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::ShellCompletions { result }
            if result.candidates.iter().any(|candidate| candidate.replacement == "remote-file.txt")
    ));
    send_request(
        &mut writer,
        &ClientRequest::CompleteShell {
            session_id: private.descriptor.id,
            line: "$cat remote".into(),
            cursor: 11,
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::Error { code, .. } if code == "remote_session_not_visible"
    ));
    send_request(
        &mut writer,
        &ClientRequest::Create {
            session: SessionCreation {
                name: "remote-home".into(),
                model: model("local"),
                cwd: "~".into(),
                persistence: PersistenceMode::Daemon,
                visibility: Visibility::Fabric,
                history: Vec::new(),
                tools: Default::default(),
                shell: Default::default(),
                skills: Vec::new(),
            },
        },
    );
    let remote_home_id = match receive_response(&mut reader) {
        ServerResponse::Created { session } => {
            assert_eq!(
                session.descriptor.cwd,
                Path::new(&std::env::var_os("HOME").unwrap())
                    .canonicalize()
                    .unwrap()
            );
            session.descriptor.id
        }
        response => panic!("unexpected create response: {response:?}"),
    };
    send_request(
        &mut writer,
        &ClientRequest::PtyStart {
            session_id: remote_home_id.clone(),
            command: "sleep 60".into(),
            size,
            terminal_type: Some("xterm-256color".into()),
        },
    );
    assert!(matches!(
        receive_response(&mut reader),
        ServerResponse::PtyStarted { .. }
    ));
    drop(writer);
    assert!(proxy.wait().unwrap().success());

    let mut after_disconnect = connect_when_ready(&socket);
    let persistent = after_disconnect.attach(remote_home_id.clone()).unwrap();
    assert!(matches!(
        persistent.descriptor.activity,
        SessionActivity::InteractiveProcess { .. }
    ));
    after_disconnect.pty_close(remote_home_id).unwrap();
}

#[test]
fn daemon_advertises_host_alias_from_config() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config_path = temporary.path().join("config.toml");
    std::fs::write(
        &config_path,
        "[session_fabric]\nhost_alias = \"rich-mini\"\n",
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .args(["--config", config_path.to_str().unwrap()])
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let client = connect_when_ready(&socket);
    assert_eq!(client.host_alias(), "rich-mini");
}

#[test]
fn probe_reports_binary_and_running_daemon_capabilities() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .args(["--host-alias", "probe-host", "--user", "probe-user"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    drop(connect_when_ready(&socket));

    let output = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("probe")
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["binary_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        report["supported_protocol_version"],
        SESSION_PROTOCOL_VERSION
    );
    assert_eq!(
        report["min_supported_protocol_version"],
        MIN_SESSION_PROTOCOL_VERSION
    );
    assert_eq!(report["daemon_status"], "ready");
    assert_eq!(report["protocol_version"], SESSION_PROTOCOL_VERSION);
    assert_eq!(report["host_alias"], "probe-host");
    assert_eq!(report["user"], "probe-user");
    assert!(report["host_id"].as_str().is_some_and(|id| !id.is_empty()));
}

#[test]
fn probe_reports_an_unavailable_daemon_without_failing_the_probe() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("missing.sock");
    let output = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("probe")
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["daemon_status"], "unavailable");
    assert!(
        report["message"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
}

#[test]
fn probe_classifies_a_protocol_rejection_as_incompatible() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let socket = state.join("incompatible.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut request)
            .unwrap();
        assert!(matches!(
            serde_json::from_str::<ClientRequest>(&request).unwrap(),
            ClientRequest::Open { .. }
        ));
        serde_json::to_writer(
            &mut stream,
            &ServerResponse::Error {
                code: "protocol_version".into(),
                message: "daemon requires a different protocol".into(),
            },
        )
        .unwrap();
        stream.write_all(b"\n").unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("probe")
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["daemon_status"], "incompatible");
    assert_eq!(report["code"], "protocol_version");
}

#[test]
fn shell_turn_continues_after_disconnect_and_replays_on_attach() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .args(["--host-alias", "test-host", "--user", "tester"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);

    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "background".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let turn_id = client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Shell {
                command: "sleep 0.1; printf daemon-owned".into(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    drop(client);

    let mut reconnected = connect_when_ready(&socket);
    for _ in 0..100 {
        match reconnected.attach("background".into()) {
            Ok(_) => break,
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    let mut after = 0;
    let mut output = String::new();
    let mut completed = false;
    for _ in 0..100 {
        let batch = reconnected
            .events(session.descriptor.id.clone(), after, 100)
            .unwrap();
        for event in batch.events {
            after = event.sequence;
            assert_eq!(event.turn_id, turn_id);
            match event.event {
                SessionEventKind::ShellOutput { text, .. } => output.push_str(&text),
                SessionEventKind::TurnCompleted => completed = true,
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed);
    assert_eq!(output, "daemon-owned");
}

#[test]
fn running_turn_survives_switching_to_another_session_and_back() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let running = client
        .create(SessionCreation {
            name: "running".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let other = client
        .create(SessionCreation {
            name: "other".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    client.switch(running.descriptor.id.clone()).unwrap();
    let turn_id = client
        .submit(
            running.descriptor.id.clone(),
            TurnInput::Shell {
                command: "sleep 0.2; printf switched-output".into(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();

    let switched = client.switch(other.descriptor.id.clone()).unwrap();
    assert_eq!(switched.descriptor.id, other.descriptor.id);
    client.switch(running.descriptor.id.clone()).unwrap();

    let mut after = 0;
    let mut output = String::new();
    let mut completed = false;
    for _ in 0..100 {
        let batch = client
            .events(running.descriptor.id.clone(), after, 100)
            .unwrap();
        for event in batch.events {
            after = event.sequence;
            assert_eq!(event.turn_id, turn_id);
            match event.event {
                SessionEventKind::ShellOutput { text, .. } => output.push_str(&text),
                SessionEventKind::TurnCompleted => completed = true,
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed);
    assert_eq!(output, "switched-output");
}

#[test]
fn event_journal_retains_completed_turns_until_its_bounds_require_eviction() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "journal".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let session_id = session.descriptor.id;
    let mut after = 0;
    let mut turn_ids = Vec::new();

    for command in ["printf first", "printf second"] {
        let turn_id = client
            .submit(
                session_id.clone(),
                TurnInput::Shell {
                    command: command.into(),
                },
                ApprovalPolicy::Ask,
            )
            .unwrap();
        let mut completed = false;
        for _ in 0..100 {
            let batch = client.events(session_id.clone(), after, 100).unwrap();
            for event in batch.events {
                after = event.sequence;
                if event.turn_id == turn_id
                    && matches!(event.event, SessionEventKind::TurnCompleted)
                {
                    completed = true;
                }
            }
            if completed {
                break;
            }
        }
        assert!(completed, "turn {turn_id} did not complete");
        turn_ids.push(turn_id);
    }

    let replay = client.events(session_id, 0, 0).unwrap();
    assert_eq!(replay.truncated_before, None);
    for turn_id in turn_ids {
        assert!(
            replay.events.iter().any(|event| {
                event.turn_id == turn_id && matches!(event.event, SessionEventKind::TurnCompleted)
            }),
            "journal discarded completed turn {turn_id}"
        );
    }
}

#[test]
fn running_shell_turn_can_be_cancelled() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "cancel".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let turn_id = client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Shell {
                command: "sleep 5".into(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    client
        .cancel(session.descriptor.id.clone(), turn_id)
        .unwrap();

    let mut after = 0;
    let mut cancelled = false;
    for _ in 0..50 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 100)
            .unwrap();
        for event in batch.events {
            after = event.sequence;
            if matches!(event.event, SessionEventKind::TurnCancelled) {
                cancelled = true;
            }
        }
        if cancelled {
            break;
        }
    }
    assert!(cancelled);
}

#[test]
fn f3_sigterm_cancels_captured_shell_process_group_before_exit() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let started = temporary.path().join("shell-started");
    let delayed = temporary.path().join("shell-delayed");
    let command = format!(
        "printf ready > {}; (sleep 0.5; printf late > {}) & wait",
        started.display(),
        delayed.display()
    );
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "shutdown-shell".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Durable,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    client
        .submit(
            session.descriptor.id,
            TurnInput::Shell { command },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    wait_for_path(&started);

    terminate_daemon(&mut daemon);
    thread::sleep(Duration::from_millis(700));
    assert!(
        !delayed.exists(),
        "shell descendant survived daemon shutdown"
    );
}

#[test]
fn f3_sigterm_cancels_agent_tool_process_group_before_exit() {
    let temporary = TempDir::new().unwrap();
    let started = temporary.path().join("agent-started");
    let delayed = temporary.path().join("agent-delayed");
    let command = format!(
        "printf ready > {}; (sleep 0.5; printf late > {}) & wait",
        started.display(),
        delayed.display()
    );
    let tool_response = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"shutdown-tool\",\"function\":{{\"name\":\"run_shell\",\"arguments\":{}}}}}]}}}}]}}\n\ndata: [DONE]\n\n",
        serde_json::to_string(&serde_json::json!({"command": command}).to_string()).unwrap()
    );
    let (base_url, model_server) = serve_sse(vec![tool_response]);
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "shutdown-agent".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Durable,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let session_id = session.descriptor.id;
    let turn_id = client
        .submit(
            session_id.clone(),
            TurnInput::Agent {
                message: "run the tool".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Auto,
        )
        .unwrap();
    let mut after = 0;
    for _ in 0..200 {
        let batch = client.events(session_id.clone(), after, 10).unwrap();
        for event in batch.events {
            after = event.sequence;
            if let SessionEventKind::Execution {
                event: ExecutionEvent::ApprovalRequested { call, .. },
            } = event.event
            {
                client
                    .approve(
                        session_id.clone(),
                        turn_id.clone(),
                        call.id,
                        ApprovalDecision::Approve,
                        interactive(),
                    )
                    .unwrap();
            }
        }
        if started.exists() {
            break;
        }
    }
    assert!(started.exists(), "agent tool did not start");

    terminate_daemon(&mut daemon);
    model_server.join().unwrap();
    thread::sleep(Duration::from_millis(700));
    assert!(
        !delayed.exists(),
        "agent tool descendant survived daemon shutdown"
    );
}

#[test]
fn f3_sigterm_terminates_pty_process_group_before_exit() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let started = temporary.path().join("pty-started");
    let delayed = temporary.path().join("pty-delayed");
    let command = format!(
        "printf ready > {}; (sleep 0.5; printf late > {}) & wait",
        started.display(),
        delayed.display()
    );
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "shutdown-pty".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Durable,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    client
        .pty_start(
            session.descriptor.id,
            command,
            PtySize {
                rows: 24,
                columns: 80,
            },
            Some("xterm-256color".into()),
        )
        .unwrap();
    wait_for_path(&started);

    terminate_daemon(&mut daemon);
    thread::sleep(Duration::from_millis(700));
    assert!(!delayed.exists(), "PTY descendant survived daemon shutdown");
}

#[test]
fn f3_sigkill_recovers_durable_shell_as_outcome_unknown() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let shell_pid = temporary.path().join("shell-pid");
    let command = format!("echo $$ > {}; sleep 30", shell_pid.display());
    let session_id;
    let process_group;
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    {
        let mut client = connect_when_ready(&socket);
        let session = client
            .create(SessionCreation {
                name: "forced-recovery".into(),
                model: model("local"),
                cwd: temporary.path().into(),
                persistence: PersistenceMode::Durable,
                visibility: Visibility::Fabric,
                history: vec![ChatMessage::system("test")],
                tools: Default::default(),
                shell: Default::default(),
                skills: Vec::new(),
            })
            .unwrap();
        session_id = session.descriptor.id;
        client
            .submit(
                session_id.clone(),
                TurnInput::Shell { command },
                ApprovalPolicy::Ask,
            )
            .unwrap();
        process_group = wait_for_pid(&shell_pid);
    }

    daemon.0.kill().unwrap();
    let status = daemon.0.wait().unwrap();
    assert!(!status.success(), "SIGKILL unexpectedly reported success");
    // SAFETY: kill(2) has no memory-safety preconditions.
    unsafe {
        libc::kill(-process_group, libc::SIGKILL);
    }

    let _restarted = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = connect_when_ready(&socket);
    let restored = client.attach(session_id).unwrap();
    assert!(restored.history.iter().any(|message| {
        message.content.contains("outcome_unknown")
            && message.content.contains("inspect external effects")
    }));
}

/// A PNG of `width` x `height` pixels.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::RgbImage::from_pixel(width, height, image::Rgb([30, 90, 160]))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .unwrap();
    bytes
}

/// The dimensions of the PNG in an `image_url` data-URL part.
fn sent_png_dimensions(part: &serde_json::Value) -> (u32, u32) {
    use base64::Engine as _;
    let url = part["image_url"]["url"].as_str().unwrap();
    let data = url.strip_prefix("data:image/png;base64,").unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap();
    let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).unwrap();
    (decoded.width(), decoded.height())
}

/// Run one agent turn to completion, failing the test if it fails.
fn complete_turn(client: &mut SessionClient, session_id: &str, input: TurnInput) {
    client
        .submit(session_id.to_owned(), input, ApprovalPolicy::Ask)
        .unwrap();
    let mut after = 0;
    for _ in 0..100 {
        let batch = client.events(session_id.to_owned(), after, 500).unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::TurnCompleted => return,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
    }
    panic!("the turn did not complete");
}

#[test]
fn attached_and_viewed_images_reach_the_model_re_encoded_and_bounded() {
    let (base_url, model_server, bodies) = common::serve_sse_recording(vec![
        sse_text("a wide part"),
        sse_tool_call(
            "call_view",
            "view_image",
            serde_json::json!({"path": "render.png"}),
        ),
        sse_text("seen it"),
    ]);
    let temporary = TempDir::new().unwrap();
    std::fs::write(temporary.path().join("render.png"), png(30, 20)).unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let binding = |vision| ModelBinding {
        profile_name: Some("fake".into()),
        provider: "openai".into(),
        model: "fake-model".into(),
        base_url: base_url.clone(),
        api_key_env: None,
        api_key_command: false,
        max_history_bytes: None,
        context_tokens: None,
        reserve_output_tokens: None,
        vision,
        max_images: None,
        anthropic: Default::default(),
        openai: Default::default(),
        think: None,
        subagents: None,
    };
    let creation = |name: &str, vision| SessionCreation {
        name: name.into(),
        model: binding(vision),
        cwd: temporary.path().into(),
        persistence: PersistenceMode::Daemon,
        visibility: Visibility::Fabric,
        history: vec![ChatMessage::system("test")],
        tools: Default::default(),
        shell: Default::default(),
        skills: Vec::new(),
    };

    // A session whose model has no vision refuses uploads.
    let blind = client.create(creation("blind", false)).unwrap();
    let refused = client
        .upload_image(blind.descriptor.id.clone(), &png(4, 4), "x.png".into())
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("not configured for images"),
        "{refused:#}"
    );

    // Nor will it attach a file on the session host.
    let refused = client
        .attach_image(blind.descriptor.id.clone(), "render.png".into())
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("not configured for images"),
        "{refused:#}"
    );
    // Viewing needs no vision model: the image is for the user.
    let viewed = client
        .view_image(blind.descriptor.id.clone(), "render.png".into())
        .unwrap();
    assert_eq!(viewed.media_type, "image/png");
    assert_eq!(viewed.bytes().unwrap(), png(30, 20));
    assert_eq!(viewed.byte_len, png(30, 20).len() as u64);
    assert!(viewed.path.is_absolute() && viewed.path.ends_with("render.png"));

    let session = client.create(creation("vision", true)).unwrap();
    let session_id = session.descriptor.id.clone();
    // A file on the session host is attached by its path, taken from the
    // session's working directory, and labelled with its name.
    let attached = client
        .attach_image(session_id.clone(), "render.png".into())
        .unwrap();
    assert_eq!((attached.width(), attached.height()), (30, 20));
    assert_eq!(attached.label(), "render.png");
    // A file that is not an image is refused by either request.
    std::fs::write(temporary.path().join("notes.png"), "plain text").unwrap();
    for refused in ["notes.png", "missing.png"] {
        assert!(
            client
                .attach_image(session_id.clone(), refused.into())
                .is_err()
        );
        assert!(
            client
                .view_image(session_id.clone(), refused.into())
                .is_err()
        );
    }
    // Garbage is refused by the daemon's decoder.
    assert!(
        client
            .upload_image(session_id.clone(), b"not an image", "bad.png".into())
            .is_err()
    );
    // A large image is scaled down by the daemon, which reports its own
    // dimensions.
    let image = client
        .upload_image(session_id.clone(), &png(3136, 1000), "wide.png".into())
        .unwrap();
    assert_eq!((image.width(), image.height()), (1568, 500));
    // A reference claiming other dimensions is refused.
    let forged = xshell_core::ImageRef::new(
        image.sha256(),
        image.media_type(),
        3136,
        1000,
        image.byte_len(),
        "wide.png",
    )
    .unwrap();
    assert!(
        client
            .submit(
                session_id.clone(),
                TurnInput::Agent {
                    message: "look".into(),
                    images: vec![forged],
                },
                ApprovalPolicy::Ask,
            )
            .is_err()
    );

    complete_turn(
        &mut client,
        &session_id,
        TurnInput::Agent {
            message: "what is this?".into(),
            images: vec![image],
        },
    );
    complete_turn(
        &mut client,
        &session_id,
        TurnInput::agent("view render.png"),
    );
    model_server.join().unwrap();

    let bodies = bodies.lock().unwrap();
    let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let attached = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .unwrap();
    assert_eq!(sent_png_dimensions(&attached["content"][1]), (1568, 500));
    assert!(
        first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "view_image")
    );
    // After the view_image call, the next request carries the file as an
    // image in a user message after the tool result.
    let after_view: serde_json::Value = serde_json::from_str(&bodies[2]).unwrap();
    let messages = after_view["messages"].as_array().unwrap();
    let tool_index = messages
        .iter()
        .position(|message| message["role"] == "tool")
        .unwrap();
    assert!(
        messages[tool_index]["content"]
            .as_str()
            .unwrap()
            .starts_with("Viewed render.png: 30x20 PNG")
    );
    let carrier = &messages[tool_index + 1];
    assert_eq!(carrier["role"], "user");
    assert_eq!(sent_png_dimensions(&carrier["content"][1]), (30, 20));
}

#[test]
fn a_vision_model_is_shown_the_sessions_stored_images() {
    let (base_url, model_server, bodies) =
        common::serve_sse_recording(vec![sse_text("a bracket"), sse_text("still a bracket")]);
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let binding = |vision| ModelBinding {
        profile_name: Some("fake".into()),
        provider: "openai".into(),
        model: "fake-model".into(),
        base_url: base_url.clone(),
        api_key_env: None,
        api_key_command: false,
        max_history_bytes: None,
        context_tokens: None,
        reserve_output_tokens: None,
        vision,
        max_images: None,
        anthropic: Default::default(),
        openai: Default::default(),
        think: None,
        subagents: None,
    };
    let session = client
        .create(SessionCreation {
            name: "vision".into(),
            model: binding(true),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let session_id = session.descriptor.id.clone();
    // Until uploads exist (A4), store the image the way the daemon will:
    // in the session's own store under the state directory.
    let store = xshell_execution::ImageStore::open(
        &state.join("images"),
        &session_id,
        xshell_execution::ImageStoreLimits::default(),
    )
    .unwrap();
    let image = store
        .put(
            b"png bytes",
            xshell_core::ImageMediaType::Png,
            8,
            6,
            "renders/bracket.png",
        )
        .unwrap();
    let history = vec![
        ChatMessage::system("test"),
        ChatMessage::user("here is the render").with_images([image]),
        ChatMessage::assistant("noted"),
    ];
    client
        .update(
            session_id.clone(),
            binding(true),
            temporary.path().into(),
            history,
        )
        .unwrap();

    let run_turn = |client: &mut SessionClient| {
        client
            .submit(
                session_id.clone(),
                TurnInput::Agent {
                    message: "what is it?".into(),
                    images: Vec::new(),
                },
                ApprovalPolicy::Ask,
            )
            .unwrap();
        let mut after = 0;
        for _ in 0..100 {
            let batch = client.events(session_id.clone(), after, 500).unwrap();
            for record in batch.events {
                after = record.sequence;
                match record.event {
                    SessionEventKind::TurnCompleted => return,
                    SessionEventKind::TurnFailed { message, .. } => {
                        panic!("turn failed: {message}")
                    }
                    _ => {}
                }
            }
        }
        panic!("the turn did not complete");
    };
    run_turn(&mut client);
    // The same session switched to a model without vision gets a placeholder.
    let history = client.snapshot(session_id.clone()).unwrap().history;
    client
        .update(
            session_id.clone(),
            binding(false),
            temporary.path().into(),
            history,
        )
        .unwrap();
    run_turn(&mut client);
    model_server.join().unwrap();

    let bodies = bodies.lock().unwrap();
    let request: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let parts = &request["messages"][1]["content"];
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(
        parts[0]["text"],
        "here is the render\n[image: renders/bracket.png, 8x6]"
    );
    assert_eq!(
        parts[1]["image_url"]["url"],
        "data:image/png;base64,cG5nIGJ5dGVz"
    );
    let blind: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let text = blind["messages"][1]["content"].as_str().unwrap();
    assert!(text.contains("not configured for images"), "{text}");
    assert!(!bodies[1].contains("base64"));
}

#[test]
fn f27_connections_without_the_control_token_control_nothing() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // The real client reads the token and works.
    let mut client = connect_when_ready(&socket);
    assert!(client.list().is_ok());

    let exchange = |open: ClientRequest, then: Option<ClientRequest>| {
        let stream = UnixStream::connect(&socket).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut replies = Vec::new();
        for request in std::iter::once(open).chain(then) {
            serde_json::to_writer(&mut writer, &request).unwrap();
            writer.write_all(b"\n").unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            replies.push(serde_json::from_str::<ServerResponse>(&line).unwrap());
        }
        replies
    };
    // No token: the identity a probe needs, and nothing else.
    let replies = exchange(ClientRequest::open("test"), Some(ClientRequest::List));
    assert!(matches!(replies[0], ServerResponse::Opened { .. }));
    assert!(
        matches!(&replies[1], ServerResponse::Error { code, .. } if code == "unauthorized"),
        "{replies:?}"
    );
    // Nor may it claim a PTY stream: refused before the ticket is looked at.
    let replies = exchange(
        ClientRequest::open("test"),
        Some(ClientRequest::PtyClaim {
            ticket: "0".repeat(32),
        }),
    );
    assert!(
        matches!(&replies[1], ServerResponse::Error { code, .. } if code == "unauthorized"),
        "{replies:?}"
    );
    // A wrong token is refused at open.
    let replies = exchange(ClientRequest::open_with_token("test", "0".repeat(64)), None);
    assert!(
        matches!(&replies[0], ServerResponse::Error { code, .. } if code == "unauthorized"),
        "{replies:?}"
    );
    // The token is private to the user and rotates with each start.
    let token_path = xshell_session::control_token_path(&socket);
    let mode = std::fs::metadata(&token_path).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );
}

#[test]
fn f21_a_second_daemon_does_not_take_over_a_running_one() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let spawn = |state: &std::path::Path, socket: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let _first = Daemon(spawn(&state, &socket));
    let mut client = connect_when_ready(&socket);

    // The same state directory, even on another socket: refused by the lock.
    let second = spawn(&state, &temporary.path().join("other.sock"))
        .wait_with_output()
        .unwrap();
    assert!(!second.status.success());
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("already using the state directory"),
        "{second:?}"
    );
    // Another state directory on the live socket: refused, socket kept.
    let other_state = temporary.path().join("other-state");
    let third = spawn(&other_state, &socket).wait_with_output().unwrap();
    assert!(!third.status.success());
    assert!(
        String::from_utf8_lossy(&third.stderr).contains("already serving"),
        "{third:?}"
    );
    // The first daemon still answers on its socket.
    assert!(client.list().is_ok());
}

#[test]
fn f33_an_agent_turn_is_refused_while_the_working_directory_is_gone() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let project = temporary.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "moved".into(),
            model: model("local"),
            cwd: project.clone(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let id = session.descriptor.id.clone();
    std::fs::remove_dir(&project).unwrap();

    let agent = || TurnInput::Agent {
        message: "hello".into(),
        images: Vec::new(),
    };
    let refused = client
        .submit(id.clone(), agent(), ApprovalPolicy::Ask)
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("working directory is unavailable"),
        "{refused:#}"
    );
    // The session did not move, and a refused turn leaves it free.
    assert_eq!(
        client.snapshot(id.clone()).unwrap().descriptor.cwd,
        session.descriptor.cwd
    );

    // `cd` is still accepted and recovers the session.
    let elsewhere = temporary.path().canonicalize().unwrap();
    complete_turn(
        &mut client,
        &id,
        TurnInput::Shell {
            command: format!("cd {}", elsewhere.display()),
        },
    );
    assert_eq!(
        client.snapshot(id.clone()).unwrap().descriptor.cwd,
        elsewhere
    );
    if let Err(error) = client.submit(id, agent(), ApprovalPolicy::Ask) {
        assert!(
            !format!("{error:#}").contains("working directory is unavailable"),
            "{error:#}"
        );
    }
}

#[test]
fn agent_turn_waits_for_remote_approval_then_continues() {
    let tool_response = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
        "\"id\":\"call_1\",\"function\":{\"name\":\"run_shell\",",
        "\"arguments\":\"{\\\"command\\\":\\\"printf approved\\\"}\"}}]}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .to_owned();
    let final_response = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"finished\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .to_owned();
    let (base_url, model_server) = serve_sse(vec![tool_response, final_response]);
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "approval".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let other = client
        .create(SessionCreation {
            name: "other-work".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    client.switch(session.descriptor.id.clone()).unwrap();
    let turn_id = client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Agent {
                message: "use the tool".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();

    let mut after = 0;
    let call_id = loop {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        let mut requested = None;
        for event in batch.events {
            after = event.sequence;
            match event.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ApprovalRequested { call, .. },
                } => requested = Some(call.id),
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        if let Some(call_id) = requested {
            break call_id;
        }
    };
    assert!(matches!(
        client
            .list()
            .unwrap()
            .into_iter()
            .find(|entry| entry.id == session.descriptor.id)
            .unwrap()
            .activity,
        SessionActivity::AgentTurn {
            phase: xshell_session::AgentTurnPhase::WaitingApproval,
            ..
        }
    ));
    let switched = client.switch(other.descriptor.id.clone()).unwrap();
    assert_eq!(switched.descriptor.id, other.descriptor.id);
    let resumed = client.switch(session.descriptor.id.clone()).unwrap();
    assert!(matches!(
        resumed.descriptor.activity,
        SessionActivity::AgentTurn {
            phase: xshell_session::AgentTurnPhase::WaitingApproval,
            ..
        }
    ));
    client
        .approve(
            session.descriptor.id.clone(),
            turn_id,
            call_id,
            ApprovalDecision::Approve,
            interactive(),
        )
        .unwrap();

    let mut completed = false;
    let mut tool_result = String::new();
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for event in batch.events {
            after = event.sequence;
            match event.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ToolResult { result, .. },
                } => tool_result = result,
                SessionEventKind::TurnCompleted => completed = true,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed);
    assert!(tool_result.contains("approved"));
    assert!(
        client
            .snapshot(session.descriptor.id)
            .unwrap()
            .history
            .iter()
            .any(|message| message.content == "finished")
    );
    model_server.join().unwrap();
}

/// One streamed Chat Completions response carrying a single tool call.

#[test]
fn f9_tool_call_from_an_unfinished_stream_never_runs() {
    let temporary = TempDir::new().unwrap();
    let marker = temporary.path().join("marker");
    // A complete-looking tool call, but the stream ends without `[DONE]` or a
    // finish reason: the connection dropped mid-response.
    let unfinished = sse_tool_call(
        "call_1",
        "run_shell",
        serde_json::json!({"command": format!("touch {}", marker.display())}),
    )
    .replace("data: [DONE]\n\n", "");
    let (base_url, model_server) = serve_sse(vec![unfinished]);
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "unfinished".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    client
        .submit_with_limits(
            session.descriptor.id.clone(),
            TurnInput::Agent {
                message: "run it".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
            without_provider_retries(),
            None,
        )
        .unwrap();

    let mut after = 0;
    let mut failure = None;
    let mut tool_events = 0;
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event:
                        ExecutionEvent::ToolRequested { .. }
                        | ExecutionEvent::ApprovalRequested { .. }
                        | ExecutionEvent::ToolDecision { .. }
                        | ExecutionEvent::ToolResult { .. },
                } => tool_events += 1,
                SessionEventKind::TurnFailed { message, .. } => failure = Some(message),
                SessionEventKind::TurnCompleted => panic!("an unfinished stream completed"),
                _ => {}
            }
        }
        if failure.is_some() {
            break;
        }
    }
    let failure = failure.expect("the turn did not fail");
    assert!(
        failure.contains("ended before the provider finished it"),
        "unexpected failure: {failure}"
    );
    assert_eq!(
        tool_events, 0,
        "the unfinished tool call reached the engine"
    );
    assert!(!marker.exists(), "the unfinished tool call ran");
    model_server.join().unwrap();
}

#[test]
fn a_dropped_response_is_retried_and_the_turn_completes() {
    let temporary = TempDir::new().unwrap();
    let marker = temporary.path().join("marker");
    // The first response is cut off after a complete-looking tool call. The
    // second, to the same request, is whole.
    let unfinished = sse_tool_call(
        "call_1",
        "run_shell",
        serde_json::json!({"command": format!("touch {}", marker.display())}),
    )
    .replace("data: [DONE]\n\n", "");
    let (base_url, model_server) = serve_sse(vec![unfinished, sse_text("recovered")]);
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "dropped".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    // The default limits: retries are on without being asked for.
    client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Agent {
                message: "run it".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Auto,
        )
        .unwrap();

    let mut after = 0;
    let mut retries = Vec::new();
    let mut answer = None;
    let mut completed = false;
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event:
                        ExecutionEvent::ProviderRetry {
                            attempt,
                            limit,
                            delay_ms,
                            reason,
                        },
                } => retries.push((attempt, limit, delay_ms, reason)),
                SessionEventKind::Execution {
                    event:
                        ExecutionEvent::AgentResponse {
                            content,
                            partial: false,
                            ..
                        },
                } => answer = Some(content),
                SessionEventKind::TurnFailed { message, .. } => {
                    panic!("the turn failed: {message}")
                }
                SessionEventKind::TurnCompleted => completed = true,
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed, "the turn did not complete");
    assert_eq!(retries.len(), 1, "{retries:?}");
    let (attempt, limit, delay_ms, reason) = &retries[0];
    assert_eq!(
        (*attempt, *limit, *delay_ms),
        (1, xshell_execution::DEFAULT_PROVIDER_RETRIES, 2000)
    );
    assert!(
        reason.contains("ended before the provider finished it"),
        "{reason}"
    );
    assert_eq!(answer.as_deref(), Some("recovered"));
    assert!(
        !marker.exists(),
        "a tool call from the cut-off response ran"
    );
    // The history holds the turn as if the first response never happened.
    let snapshot = client.snapshot(session.descriptor.id.clone()).unwrap();
    let roles: Vec<_> = snapshot
        .history
        .iter()
        .map(|message| format!("{:?}", message.role))
        .collect();
    assert_eq!(roles, ["System", "User", "Assistant"]);
    model_server.join().unwrap();
}

#[test]
fn subagent_approval_round_trips_through_the_daemon_under_its_scoped_id() {
    // Parent delegates; the subagent asks to run a command; the subagent
    // answers; the parent answers. One fake provider serves all four requests.
    let (base_url, model_server) = serve_sse(vec![
        sse_tool_call(
            "call_1",
            "delegate_task",
            serde_json::json!({"task": "print a word", "tools": "inherit"}),
        ),
        sse_tool_call(
            "call_1",
            "run_shell",
            serde_json::json!({"command": "printf approved"}),
        ),
        sse_text("the subagent printed approved"),
        sse_text("parent finished"),
    ]);
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "delegation".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let turn_id = client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Agent {
                message: "delegate it".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();

    let mut after = 0;
    let call_id = loop {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        let mut requested = None;
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution { event } => {
                    if let ExecutionEvent::ApprovalRequested { call, .. } = event.innermost() {
                        assert!(
                            matches!(event, ExecutionEvent::Subagent { ref agent, .. } if agent == "delegate-1"),
                            "the approval should arrive wrapped as the subagent's"
                        );
                        requested = Some(call.id.clone());
                    }
                }
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        if let Some(call_id) = requested {
            break call_id;
        }
    };
    // Scoped, so it cannot collide with the parent's own `call_1`.
    assert_eq!(call_id, "delegate-1/call_1");
    client
        .approve(
            session.descriptor.id.clone(),
            turn_id,
            call_id,
            ApprovalDecision::Approve,
            interactive(),
        )
        .unwrap();

    let mut completed = false;
    let mut parent_results = Vec::new();
    let mut child_results = Vec::new();
    let mut outcomes = Vec::new();
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution { event } => match event {
                    ExecutionEvent::ToolResult { result, .. } => parent_results.push(result),
                    ExecutionEvent::SubagentFinished { outcome, .. } => outcomes.push(outcome),
                    ExecutionEvent::Subagent { event, .. } => {
                        if let ExecutionEvent::ToolResult { result, .. } = *event {
                            child_results.push(result);
                        }
                    }
                    _ => {}
                },
                SessionEventKind::TurnCompleted => completed = true,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed);
    assert_eq!(child_results.len(), 1);
    assert!(child_results[0].contains("approved"));
    assert_eq!(outcomes, ["completed"]);
    assert_eq!(parent_results, ["the subagent printed approved"]);
    let history = client.snapshot(session.descriptor.id).unwrap().history;
    assert_eq!(history.last().unwrap().content, "parent finished");
    // The subagent's own request never enters the parent's conversation.
    assert!(
        !history
            .iter()
            .any(|message| message.content == "print a word")
    );
    model_server.join().unwrap();
}

/// Serve `connections` requests, one per connection, each answered with what
/// `answer` makes of its body, which may arrive in any order.
fn serve_sse_by(
    connections: usize,
    answer: impl Fn(&str) -> String + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for _ in 0..connections {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let header_end = loop {
                let count = socket.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
                if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() - header_end < content_length {
                let count = socket.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..count]);
            }
            let body = answer(&String::from_utf8_lossy(&request[header_end..]));
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    (format!("http://{address}"), handle)
}

#[test]
fn parallel_subagents_put_their_approvals_to_the_client_one_at_a_time() {
    // The parent delegates two tasks in one response. Each subagent asks to
    // run a command, then answers; the parent then finishes. The provider
    // answers by what each request holds, since the subagents' requests
    // arrive in either order.
    let (base_url, model_server) = serve_sse_by(6, |body| {
        let subagent = body.contains("You are a subagent");
        let has_result = body.contains("\"role\":\"tool\"");
        let word = ["alpha", "beta"]
            .into_iter()
            .find(|word| body.contains(&format!("say {word}")))
            .unwrap_or("");
        match (subagent, has_result) {
            (false, false) => {
                let call = |id: &str, word: &str| {
                    serde_json::json!({
                        "index": if id == "call_1" { 0 } else { 1 },
                        "id": id,
                        "function": {
                            "name": "delegate_task",
                            "arguments": serde_json::json!({
                                "task": format!("say {word}"),
                                "tools": "inherit",
                            }).to_string(),
                        },
                    })
                };
                let chunk = serde_json::json!({"choices": [{"delta": {"tool_calls": [
                    call("call_1", "alpha"),
                    call("call_2", "beta"),
                ]}}]});
                format!("data: {chunk}\n\ndata: [DONE]\n\n")
            }
            (true, false) => sse_tool_call(
                "call_1",
                "run_shell",
                serde_json::json!({"command": format!("printf {word}")}),
            ),
            (true, true) => sse_text(&format!("said {word}")),
            (false, true) => sse_text("parent finished"),
        }
    });
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "parallel".into(),
            model: fake_binding("fake-model", &base_url),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let turn_id = client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Agent {
                message: "delegate both".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();

    let mut after = 0;
    let mut order = Vec::new();
    let mut open: Option<String> = None;
    let mut asked = Vec::new();
    let mut parent_results = Vec::new();
    let mut completed = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !completed && Instant::now() < deadline {
        let batch = client
            .events(session.descriptor.id.clone(), after, 200)
            .unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution { event } => {
                    match &event {
                        ExecutionEvent::SubagentStarted { agent, .. } => {
                            order.push(format!("start {agent}"));
                        }
                        ExecutionEvent::SubagentFinished { agent, outcome, .. } => {
                            assert_eq!(outcome, "completed");
                            order.push(format!("finish {agent}"));
                        }
                        ExecutionEvent::ToolResult { result, .. } => {
                            parent_results.push(result.clone());
                        }
                        _ => {}
                    }
                    if let ExecutionEvent::ApprovalRequested { call, .. } = event.innermost() {
                        assert!(open.is_none(), "a second prompt while {open:?} was open");
                        asked.push(call.id.clone());
                        open = Some(call.id.clone());
                    }
                }
                SessionEventKind::TurnCompleted => completed = true,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        // Answer the open prompt only after the events so far are read, so
        // a second prompt would have shown up beside it.
        if let Some(call_id) = open.take() {
            thread::sleep(Duration::from_millis(100));
            let batch = client
                .events(session.descriptor.id.clone(), after, 0)
                .unwrap();
            assert!(
                !batch.events.iter().any(|record| matches!(
                    &record.event,
                    SessionEventKind::Execution { event }
                        if matches!(event.innermost(), ExecutionEvent::ApprovalRequested { .. })
                )),
                "a second prompt while {call_id} was open"
            );
            client
                .approve(
                    session.descriptor.id.clone(),
                    turn_id.clone(),
                    call_id,
                    ApprovalDecision::Approve,
                    interactive(),
                )
                .unwrap();
        }
    }
    assert!(completed, "the turn did not complete");
    asked.sort();
    assert_eq!(asked, ["delegate-1/call_1", "delegate-2/call_1"]);
    // Both ran at once: each started before either finished.
    assert_eq!(&order[..2], ["start delegate-1", "start delegate-2"]);
    assert_eq!(parent_results, ["said alpha", "said beta"]);
    let history = client.snapshot(session.descriptor.id).unwrap().history;
    assert_eq!(history.last().unwrap().content, "parent finished");
    model_server.join().unwrap();
}

/// A binding for the fake provider at `base_url`, as model `model`.
fn fake_binding(model: &str, base_url: &str) -> ModelBinding {
    ModelBinding {
        profile_name: None,
        provider: "openai".into(),
        model: model.into(),
        base_url: base_url.into(),
        ..self::model("unused")
    }
}

#[test]
fn subagents_run_on_the_models_the_session_names_for_them() {
    // The parent delegates twice: a read-only task, then one with its
    // tools. Each model is its own server, so each request shows which
    // model it went to.
    let (parent_url, parent_server, parent_requests) = serve_sse_recording(vec![
        sse_tool_call(
            "call_1",
            "delegate_task",
            serde_json::json!({"task": "read something"}),
        ),
        sse_tool_call(
            "call_2",
            "delegate_task",
            serde_json::json!({"task": "change something", "tools": "inherit"}),
        ),
        sse_text("parent finished"),
    ]);
    let (reader_url, reader_server, reader_requests) =
        serve_sse_recording(vec![sse_text("read it")]);
    let (actor_url, actor_server, actor_requests) =
        serve_sse_recording(vec![sse_text("changed it")]);
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let mut binding = fake_binding("parent-model", &parent_url);
    binding.subagents = Some(Box::new(SubagentBindings {
        default: Some(fake_binding("reader-model", &reader_url)),
        inherit: Some(ModelBinding {
            profile_name: Some("actor".into()),
            ..fake_binding("actor-model", &actor_url)
        }),
    }));
    let session = client
        .create(SessionCreation {
            name: "subagent-models".into(),
            model: binding.clone(),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    // The session keeps the subagents' models.
    assert_eq!(session.descriptor.model, binding);
    client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Agent {
                message: "delegate both".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Auto,
        )
        .unwrap();

    let mut after = 0;
    let mut started = Vec::new();
    let mut completed = false;
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::SubagentStarted { agent, model, .. },
                } => started.push((agent, model)),
                SessionEventKind::TurnCompleted => completed = true,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed, "the turn did not complete");
    assert_eq!(
        started,
        [
            ("delegate-1".to_owned(), Some("reader-model".to_owned())),
            (
                "delegate-2".to_owned(),
                Some("actor (actor-model)".to_owned())
            ),
        ]
    );
    parent_server.join().unwrap();
    reader_server.join().unwrap();
    actor_server.join().unwrap();
    let model_of = |body: &String| -> String {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["model"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let parent = parent_requests.lock().unwrap();
    assert_eq!(parent.len(), 3);
    assert!(parent.iter().all(|body| model_of(body) == "parent-model"));
    let reader = reader_requests.lock().unwrap();
    assert_eq!(model_of(&reader[0]), "reader-model");
    assert!(reader[0].contains("read something"));
    let actor = actor_requests.lock().unwrap();
    assert_eq!(model_of(&actor[0]), "actor-model");
    assert!(actor[0].contains("change something"));
    // The parent got each subagent's answer as the tool result.
    assert!(parent[2].contains("read it") && parent[2].contains("changed it"));
}

#[test]
fn a_subagent_model_is_held_to_the_hosts_credential_routes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let creation = |binding: ModelBinding| SessionCreation {
        name: "refused".into(),
        model: binding,
        cwd: temporary.path().into(),
        persistence: PersistenceMode::Daemon,
        visibility: Visibility::Fabric,
        history: Vec::new(),
        tools: Default::default(),
        shell: Default::default(),
        skills: Vec::new(),
    };

    // A credential this host has no profile for may not go to a subagent's
    // model any more than to the session's own.
    let mut binding = fake_binding("m", "http://127.0.0.1:1");
    binding.subagents = Some(Box::new(SubagentBindings {
        default: None,
        inherit: Some(ModelBinding {
            api_key_env: Some("SOMEONE_ELSES_KEY".into()),
            ..fake_binding("m", "https://elsewhere.example")
        }),
    }));
    let error = format!("{:#}", client.create(creation(binding)).unwrap_err());
    assert!(error.contains("the inherit subagent model"), "{error}");
    assert!(
        error.contains("no model profile that sends that credential"),
        "{error}"
    );

    // Subagents do not delegate, so their models name no subagents.
    let mut nested = fake_binding("m", "http://127.0.0.1:1");
    nested.subagents = Some(Box::new(SubagentBindings::default()));
    let mut binding = fake_binding("m", "http://127.0.0.1:1");
    binding.subagents = Some(Box::new(SubagentBindings {
        default: Some(nested),
        inherit: None,
    }));
    let error = format!("{:#}", client.create(creation(binding)).unwrap_err());
    assert!(error.contains("subagents do not delegate"), "{error}");
    assert!(client.list().unwrap().is_empty());
}

#[test]
fn f1_failed_agent_effect_survives_durable_session_reload() {
    let temporary = TempDir::new().unwrap();
    let marker = temporary.path().join("effect-marker");
    let command = format!("printf persisted > {}", marker.display());
    let tool_response = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"effect\",\"function\":{{\"name\":\"run_shell\",\"arguments\":{}}}}}]}}}}]}}\n\ndata: [DONE]\n\n",
        serde_json::to_string(&serde_json::json!({"command": command}).to_string()).unwrap()
    );
    let (base_url, model_server) = serve_sse(vec![tool_response]);
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let session_id;
    {
        let _daemon = Daemon(
            Command::new(env!("CARGO_BIN_EXE_xshelld"))
                .arg("--no-user-config")
                .args(["--state-directory", state.to_str().unwrap()])
                .args(["--socket", socket.to_str().unwrap()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut client = connect_when_ready(&socket);
        let session = client
            .create(SessionCreation {
                name: "effect-recovery".into(),
                model: ModelBinding {
                    profile_name: Some("fake".into()),
                    provider: "openai".into(),
                    model: "fake-model".into(),
                    base_url,
                    api_key_env: None,
                    api_key_command: false,
                    max_history_bytes: None,
                    context_tokens: None,
                    reserve_output_tokens: None,
                    vision: false,
                    max_images: None,
                    anthropic: Default::default(),
                    openai: Default::default(),
                    think: None,
                    subagents: None,
                },
                cwd: temporary.path().into(),
                persistence: PersistenceMode::Durable,
                visibility: Visibility::Fabric,
                history: vec![ChatMessage::system("test")],
                tools: Default::default(),
                shell: Default::default(),
                skills: Vec::new(),
            })
            .unwrap();
        session_id = session.descriptor.id.clone();
        let turn_id = client
            .submit_with_limits(
                session_id.clone(),
                TurnInput::Agent {
                    message: "perform effect".into(),
                    images: Vec::new(),
                },
                ApprovalPolicy::Auto,
                without_provider_retries(),
                None,
            )
            .unwrap();

        let mut after = 0;
        let mut failed = false;
        for _ in 0..100 {
            let batch = client.events(session_id.clone(), after, 100).unwrap();
            for event in batch.events {
                after = event.sequence;
                match event.event {
                    SessionEventKind::Execution {
                        event: ExecutionEvent::ApprovalRequested { call, .. },
                    } => client
                        .approve(
                            session_id.clone(),
                            turn_id.clone(),
                            call.id,
                            ApprovalDecision::Approve,
                            interactive(),
                        )
                        .unwrap(),
                    SessionEventKind::TurnFailed { .. } => failed = true,
                    _ => {}
                }
            }
            if failed {
                break;
            }
        }
        assert!(failed, "F1 turn did not reach a failed terminal state");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "persisted");
        model_server.join().unwrap();
    }

    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = connect_when_ready(&socket);
    let restored = client.attach(session_id).unwrap();
    assert!(restored.history.iter().any(|message| {
        message.tool_call_id.as_deref() == Some("effect") && message.content.contains("exit status")
    }));
    assert!(
        restored
            .history
            .last()
            .unwrap()
            .content
            .contains("provider failed")
    );
}

/// Locate the `xshell-auditd` binary built alongside this test. Cargo only
/// exposes `CARGO_BIN_EXE_*` for the current package, so derive it from the
/// known xshelld path.
fn auditd_binary() -> std::path::PathBuf {
    let xshelld = std::path::PathBuf::from(env!("CARGO_BIN_EXE_xshelld"));
    let candidate = xshelld.with_file_name("xshell-auditd");
    if !candidate.exists() {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", "xshell-audit", "--bin", "xshell-auditd"])
            .status()
            .expect("cargo build for xshell-auditd");
        assert!(status.success(), "could not build xshell-auditd");
    }
    assert!(
        candidate.exists(),
        "xshell-auditd not found at {}",
        candidate.display()
    );
    candidate
}

#[test]
fn daemon_audits_execution_without_an_attached_client() {
    let temporary = TempDir::new().unwrap();
    let audit_directory = temporary.path().join("audit");
    let audit_socket = temporary.path().join("audit.sock");
    let auditd = Command::new(auditd_binary())
        .arg("--directory")
        .arg(&audit_directory)
        .arg("--socket")
        .arg(&audit_socket)
        .args(["--checkpoint-interval", "2"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _auditd = Daemon(auditd);
    wait_for_audit_service(&audit_socket);
    assert!(audit_socket.exists(), "audit daemon did not start");

    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config_path = temporary.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[audit]\nenabled = true\nrequired = true\nsocket = {:?}\n",
            audit_socket.to_str().unwrap()
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .args(["--config", config_path.to_str().unwrap()])
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .args(["--host-alias", "audited-host", "--user", "tester"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);

    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "audited".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Shell {
                command: "sleep 0.1; printf audited".into(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    // Disconnect immediately: nobody is attached while the command runs.
    drop(client);

    let mut reconnected = connect_when_ready(&socket);
    for _ in 0..100 {
        match reconnected.attach("audited".into()) {
            Ok(_) => break,
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    let mut after = 0;
    let mut completed = false;
    for _ in 0..100 {
        let batch = reconnected
            .events(session.descriptor.id.clone(), after, 100)
            .unwrap();
        for event in batch.events {
            after = event.sequence;
            if matches!(event.event, SessionEventKind::TurnCompleted) {
                completed = true;
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed);
    let pty_command = "printf pty-audited";
    reconnected
        .pty_start(
            session.descriptor.id.clone(),
            pty_command.into(),
            PtySize {
                rows: 24,
                columns: 80,
            },
            Some("xterm-256color".into()),
        )
        .unwrap();
    for _ in 0..100 {
        let finished = reconnected
            .list()
            .unwrap()
            .iter()
            .find(|candidate| candidate.id == session.descriptor.id)
            .is_some_and(|candidate| candidate.activity == SessionActivity::Idle);
        if finished {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        reconnected
            .list()
            .unwrap()
            .iter()
            .find(|candidate| candidate.id == session.descriptor.id)
            .is_some_and(|candidate| candidate.activity == SessionActivity::Idle),
        "terminal job did not finish"
    );
    // Closing the xshell session finalizes its audit log.
    reconnected.close(Some("audited".into())).unwrap();
    drop(reconnected);

    // Find the daemon's audit session (not the startup probe) and verify it.
    let sessions_dir = audit_directory.join("sessions");
    let public_key = audit_directory.join("signing-key.pub");
    let mut found = false;
    for _ in 0..100 {
        for entry in std::fs::read_dir(&sessions_dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            if !text.contains("\"shell_finished\"") {
                continue;
            }
            let report = xshell_audit::verify_log(&path, &public_key).unwrap();
            assert!(report.final_checkpoint, "audit log lacks final checkpoint");
            assert!(text.contains("\"logical_session_attached\""));
            assert!(text.contains("\"route\":\"shell\""));
            assert!(text.contains("printf audited"));
            assert!(text.contains("\"outcome\":\"exit status: 0\""));
            assert!(text.contains("\"route\":\"shell_terminal\""));
            assert!(text.contains(pty_command));
            assert!(text.contains("\"session_ended\""));
            // Default policy: terminal lifecycle is audited, the byte stream is
            // not, and the session's first record says so explicitly.
            assert!(text.contains("\"terminal_stream\":false"));
            assert!(
                !text.contains("\"type\":\"terminal_stream\""),
                "stream bytes were recorded without opt-in"
            );
            found = true;
        }
        if found {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        found,
        "no daemon-written audit log contained the shell turn"
    );
}

#[test]
fn required_audit_failure_releases_turn_reservation_and_prevents_execution() {
    let temporary = TempDir::new().unwrap();
    let audit_directory = temporary.path().join("audit");
    let audit_socket = temporary.path().join("audit.sock");
    let mut auditd = Daemon(
        Command::new(auditd_binary())
            .arg("--directory")
            .arg(&audit_directory)
            .arg("--socket")
            .arg(&audit_socket)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for_audit_service(&audit_socket);

    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config_path = temporary.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[audit]\nenabled = true\nrequired = true\nsocket = {:?}\n",
            audit_socket.to_str().unwrap()
        ),
    )
    .unwrap();
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .args(["--config", config_path.to_str().unwrap()])
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "audit-fail-closed".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();

    auditd.0.kill().unwrap();
    auditd.0.wait().unwrap();
    let marker = temporary.path().join("must-not-exist");
    let command = format!("touch {}", marker.display());
    let error = client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Shell {
                command: command.clone(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap_err();

    assert!(error.to_string().contains("required audit"));
    assert!(!marker.exists());
    assert_eq!(
        client
            .list()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == session.descriptor.id)
            .unwrap()
            .activity,
        SessionActivity::Idle,
        "a refused turn must release its active-turn reservation"
    );

    let error = client
        .pty_start(
            session.descriptor.id.clone(),
            command.clone(),
            PtySize {
                rows: 24,
                columns: 80,
            },
            Some("xterm-256color".into()),
        )
        .unwrap_err();

    assert!(error.to_string().contains("required audit"));
    assert!(!marker.exists());
    assert_eq!(
        client
            .list()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == session.descriptor.id)
            .unwrap()
            .activity,
        SessionActivity::Idle
    );
}

#[test]
fn daemon_clamps_client_approval_to_its_configured_ceiling() {
    let tool_response = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
        "\"id\":\"call_1\",\"function\":{\"name\":\"run_shell\",",
        "\"arguments\":\"{\\\"command\\\":\\\"printf must-not-run\\\"}\"}}]}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .to_owned();
    let final_response = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"finished\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .to_owned();
    let (base_url, model_server) = serve_sse(vec![tool_response, final_response]);
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config_path = temporary.path().join("config.toml");
    std::fs::write(
        &config_path,
        "[session_fabric]\nenabled = true\nmax_approval = \"off\"\n",
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .args(["--config", config_path.to_str().unwrap()])
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "clamped".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    // The client asks for unattended execution; the daemon must not grant it.
    client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Agent {
                message: "run it".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Auto,
        )
        .unwrap();

    let mut after = 0;
    let mut completed = false;
    let mut saw_clamp = false;
    let mut saw_prompt = false;
    let mut decision = None;
    let mut result = None;
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for event in batch.events {
            after = event.sequence;
            match event.event {
                SessionEventKind::TurnStarted {
                    approval,
                    requested_approval,
                    ..
                } => {
                    assert_eq!(approval, ApprovalPolicy::Off);
                    assert_eq!(requested_approval, Some(ApprovalPolicy::Auto));
                    saw_clamp = true;
                }
                SessionEventKind::Execution {
                    event: ExecutionEvent::ApprovalRequested { .. },
                } => saw_prompt = true,
                SessionEventKind::Execution {
                    event: ExecutionEvent::ToolDecision { decision: d, .. },
                } => decision = Some(d),
                SessionEventKind::Execution {
                    event: ExecutionEvent::ToolResult { result: r, .. },
                } => result = Some(r),
                SessionEventKind::TurnCompleted => completed = true,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    model_server.join().unwrap();
    assert!(completed);
    assert!(saw_clamp, "TurnStarted did not report the clamped policy");
    assert!(!saw_prompt, "policy off must not prompt");
    assert_eq!(decision, Some(ApprovalDecision::Deny));
    assert_eq!(
        result.as_deref(),
        Some("tool denied: the approval mode is off")
    );
}

/// Decode the `TerminalStream` records of one direction from an audit log,
/// in offset order, returning the reassembled byte stream and the dropped
/// count reported by the job's summary record (0 if none).
fn terminal_stream_bytes(log_text: &str, command: &str, direction: &str) -> (Vec<u8>, u64) {
    use base64::Engine;
    let mut chunks = Vec::new();
    let mut dropped = 0;
    for line in log_text.lines() {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        let Some(event) = value.pointer("/body/event") else {
            continue;
        };
        if event["type"] != "terminal_stream" || event["command"] != command {
            continue;
        }
        if event["direction"] == "summary" {
            dropped = event["dropped_bytes"].as_u64().unwrap();
            continue;
        }
        if event["direction"] != direction {
            continue;
        }
        assert_eq!(event["dropped_bytes"], 0);
        let offset = event["offset"].as_u64().unwrap();
        let data = base64::engine::general_purpose::STANDARD
            .decode(event["data"].as_str().unwrap())
            .unwrap();
        chunks.push((offset, data));
    }
    chunks.sort_by_key(|(offset, _)| *offset);
    let mut stream = Vec::new();
    for (offset, data) in chunks {
        assert_eq!(
            offset as usize,
            stream.len(),
            "stream offsets are not contiguous"
        );
        stream.extend(data);
    }
    (stream, dropped)
}

struct AuditedFabric {
    _auditd: Daemon,
    _daemon: Daemon,
    audit_directory: PathBuf,
    state: PathBuf,
    socket: PathBuf,
}

fn start_audited_fabric(temporary: &TempDir, extra_audit_config: &str) -> AuditedFabric {
    let audit_directory = temporary.path().join("audit");
    let audit_socket = temporary.path().join("audit.sock");
    let auditd = Daemon(
        Command::new(auditd_binary())
            .arg("--directory")
            .arg(&audit_directory)
            .arg("--socket")
            .arg(&audit_socket)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for_audit_service(&audit_socket);

    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config_path = temporary.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[audit]\nenabled = true\nrequired = true\nsocket = {:?}\n{extra_audit_config}",
            audit_socket.to_str().unwrap()
        ),
    )
    .unwrap();
    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .args(["--config", config_path.to_str().unwrap()])
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    AuditedFabric {
        _auditd: auditd,
        _daemon: daemon,
        audit_directory,
        state,
        socket,
    }
}

/// The audit events in a daemon-written log, in order.
fn audit_events(log: &str) -> Vec<serde_json::Value> {
    log.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|record| {
            record
                .pointer("/body/event")
                .or_else(|| record.get("event"))
                .cloned()
        })
        .collect()
}

#[test]
fn h3_audit_records_turn_authority_and_what_decided_each_call() {
    let temporary = TempDir::new().unwrap();
    let fabric = start_audited_fabric(
        &temporary,
        "[session_fabric.approval_policy]\ndenied = [\"run_shell: shutdown *\"]\n",
    );
    let calls = [("call-printf", "printf ok"), ("call-rm", "rm -rf build")];
    let tool_calls: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, command))| {
            serde_json::json!({
                "index": index,
                "id": id,
                "function": {
                    "name": "run_shell",
                    "arguments": serde_json::json!({"command": command}).to_string(),
                },
            })
        })
        .collect();
    let tool_response = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices": [{"delta": {"tool_calls": tool_calls}}]})
    );
    let done_response =
        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: [DONE]\n\n";
    let (base_url, _model_server) = serve_sse(vec![tool_response, done_response.into()]);

    let mut client = connect_when_ready(&fabric.socket);
    let session = client
        .create(SessionCreation {
            name: "h3".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let session_id = session.descriptor.id.clone();
    let overlay = xshell_execution::PolicyConfig {
        denied: vec!["run_shell: rm *".into()],
        ..xshell_execution::PolicyConfig::default()
    };
    let turn_id = client
        .submit_with_limits(
            session_id.clone(),
            TurnInput::Agent {
                message: "clean up".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
            None,
            Some(overlay.clone()),
        )
        .unwrap();

    let mut after = 0;
    let mut completed = false;
    let mut summary = None;
    for _ in 0..200 {
        let batch = client.events(session_id.clone(), after, 50).unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ApprovalRequested { call, .. },
                } => client
                    .approve(
                        session_id.clone(),
                        turn_id.clone(),
                        call.id,
                        ApprovalDecision::Approve,
                        interactive(),
                    )
                    .unwrap(),
                SessionEventKind::TurnSummary { usage, audit } => summary = Some((usage, audit)),
                SessionEventKind::TurnCompleted => completed = true,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed, "the turn did not complete");
    client.close(Some("h3".into())).unwrap();
    drop(client);

    let sessions_dir = fabric.audit_directory.join("sessions");
    let public_key = fabric.audit_directory.join("signing-key.pub");
    let mut log = None;
    for _ in 0..100 {
        log = std::fs::read_dir(&sessions_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                std::fs::read_to_string(path).is_ok_and(|text| {
                    text.contains("\"turn_started\"") && text.contains("\"session_ended\"")
                })
            });
        if log.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let log = log.expect("no audit log recorded the agent turn");
    xshell_audit::verify_log(&log, &public_key).unwrap();
    let events = audit_events(&std::fs::read_to_string(&log).unwrap());

    let started = events
        .iter()
        .position(|event| event["type"] == "turn_started")
        .unwrap();
    let authority = &events[started];
    assert_eq!(authority["turn_id"], turn_id);
    assert_eq!(authority["approval"], "ask");
    assert_eq!(
        authority["limits"],
        serde_json::to_value(xshell_execution::TurnLimits::default()).unwrap()
    );
    let base = xshell_execution::PolicyConfig {
        denied: vec!["run_shell: shutdown *".into()],
        ..xshell_execution::PolicyConfig::default()
    };
    assert_eq!(
        authority["base_policy"]["sha256"],
        xshell_execution::policy_identity(&base).unwrap()
    );
    assert_eq!(
        authority["base_policy"]["policy"],
        serde_json::to_value(&base).unwrap()
    );
    assert_eq!(
        authority["overlay_policy"]["sha256"],
        xshell_execution::policy_identity(&overlay).unwrap()
    );

    let decision = |call_id: &str| {
        events[started..]
            .iter()
            .find(|event| event["type"] == "tool_decision" && event["call_id"] == call_id)
            .unwrap_or_else(|| panic!("no decision for {call_id}"))
            .clone()
    };
    let printf = decision("call-printf");
    assert_eq!(printf["decision"], "approve");
    assert_eq!(printf["basis"], serde_json::json!({"kind": "mode_default"}));
    assert_eq!(
        printf["approval"],
        serde_json::json!({"approver": "interactive"})
    );
    let rm = decision("call-rm");
    assert_eq!(rm["decision"], "deny");
    assert_eq!(
        rm["basis"],
        serde_json::json!({
            "kind": "entry",
            "policy": "overlay",
            "list": "denied",
            "entry": "run_shell: rm *",
        })
    );
    assert!(rm.get("approval").is_none(), "nobody was asked about rm");

    // H1/H4: the turn ends with a signed record of its outcome and usage, and
    // the summary the client saw points at exactly that record.
    let (usage, audit) = summary.expect("the turn reported no summary");
    let usage = usage.expect("an agent turn reports its usage");
    assert_eq!(usage.model_rounds.used, Some(2));
    assert_eq!(usage.tool_dispatches.used, Some(2));
    let audit = audit.expect("an audited turn reports where its records are");
    let records: Vec<serde_json::Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|record: &serde_json::Value| record.pointer("/body/sequence").is_some())
        .collect();
    let at = |sequence: u64| {
        records
            .iter()
            .find(|record| record["body"]["sequence"] == sequence)
            .unwrap_or_else(|| panic!("no record {sequence}"))
    };
    let last = at(audit.last_sequence);
    assert_eq!(last["record_hash"], audit.record_hash);
    assert_eq!(last["body"]["session_id"], audit.audit_session_id);
    let finished = &last["body"]["event"];
    assert_eq!(finished["type"], "turn_finished");
    assert_eq!(finished["turn_id"], turn_id);
    assert_eq!(finished["outcome"], "completed");
    assert_eq!(finished["usage"], serde_json::to_value(usage).unwrap());
    let first = at(audit.first_sequence.expect("one audit connection"));
    assert_eq!(first["body"]["event"]["type"], "input");
    assert!(audit.first_sequence.unwrap() < audit.last_sequence);
}

/// Run one terminal job to completion through the daemon, feeding it `input`
/// over the PTY stream transport, and return the finalized daemon audit log.
fn run_terminal_job_and_collect_log(
    fabric: &AuditedFabric,
    session_name: &str,
    command: &str,
    input: &[u8],
) -> String {
    let mut client = connect_when_ready(&fabric.socket);
    let session = client
        .create(SessionCreation {
            name: session_name.into(),
            model: model("local"),
            cwd: std::env::temp_dir(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let ticket = client
        .pty_start(
            session.descriptor.id.clone(),
            command.into(),
            PtySize {
                rows: 24,
                columns: 80,
            },
            Some("xterm-256color".into()),
        )
        .unwrap();
    let (mut proxy, mut proxy_input, mut proxy_output) =
        spawn_pty_proxy(&fabric.state, &fabric.socket, &ticket.ticket);
    assert_eq!(
        read_server_frame(&mut proxy_output).unwrap(),
        ServerPtyFrame::Ready
    );
    if !input.is_empty() {
        write_client_frame(&mut proxy_input, &ClientPtyFrame::Input(input.to_vec())).unwrap();
    }
    loop {
        match read_server_frame(&mut proxy_output).unwrap() {
            ServerPtyFrame::Exit(_) => break,
            ServerPtyFrame::Output { .. } => {}
            frame => panic!("unexpected PTY frame: {frame:?}"),
        }
    }
    drop(proxy_input);
    assert!(proxy.wait().unwrap().success());
    for _ in 0..300 {
        let finished = client
            .list()
            .unwrap()
            .iter()
            .find(|candidate| candidate.id == session.descriptor.id)
            .is_some_and(|candidate| candidate.activity == SessionActivity::Idle);
        if finished {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    client.close(Some(session_name.into())).unwrap();
    drop(client);

    collect_finalized_terminal_log(fabric, command)
}

fn collect_finalized_terminal_log(fabric: &AuditedFabric, command: &str) -> String {
    let sessions_dir = fabric.audit_directory.join("sessions");
    let public_key = fabric.audit_directory.join("signing-key.pub");
    for _ in 0..200 {
        for entry in std::fs::read_dir(&sessions_dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            if !text.contains("\"shell_finished\"") || !text.contains("\"session_ended\"") {
                continue;
            }
            if !text.contains(&serde_json::to_string(command).unwrap()) {
                continue;
            }
            let report = xshell_audit::verify_log(&path, &public_key).unwrap();
            assert!(report.final_checkpoint, "audit log lacks final checkpoint");
            return text;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("no finalized daemon audit log for {command}");
}

#[test]
fn f3_sigterm_records_shell_resolution_before_final_audit_closure() {
    let temporary = TempDir::new().unwrap();
    let mut fabric = start_audited_fabric(&temporary, "");
    let started = temporary.path().join("audited-shutdown-started");
    let command = format!("printf ready > {}; sleep 30", started.display());
    let mut client = connect_when_ready(&fabric.socket);
    let session = client
        .create(SessionCreation {
            name: "audited-shutdown".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Durable,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    client
        .submit(
            session.descriptor.id,
            TurnInput::Shell {
                command: command.clone(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    wait_for_path(&started);

    terminate_daemon(&mut fabric._daemon);
    drop(client);
    let text = collect_finalized_terminal_log(&fabric, &command);
    let finished_at = text.rfind("\"shell_finished\"").unwrap();
    let ended_at = text.rfind("\"session_ended\"").unwrap();
    assert!(
        finished_at < ended_at,
        "audit closed before shell resolution"
    );
}

#[test]
fn rejected_duplicate_submit_is_not_recorded_as_accepted_input() {
    let temporary = TempDir::new().unwrap();
    let fabric = start_audited_fabric(&temporary, "");
    let mut client = connect_when_ready(&fabric.socket);
    let session = client
        .create(SessionCreation {
            name: "duplicate-submit".into(),
            model: model("local"),
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let accepted = "sleep 0.25; printf accepted-marker";
    let accepted_turn = client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Shell {
                command: accepted.into(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    let rejected = "printf rejected-marker";
    let error = client
        .submit(
            session.descriptor.id.clone(),
            TurnInput::Shell {
                command: rejected.into(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap_err();
    assert!(error.to_string().contains("already has active turn"));

    let mut after = 0;
    let mut completed = false;
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 100)
            .unwrap();
        for event in batch.events {
            after = event.sequence;
            if event.turn_id == accepted_turn
                && matches!(event.event, SessionEventKind::TurnCompleted)
            {
                completed = true;
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed, "accepted turn did not complete");
    client.close(Some("duplicate-submit".into())).unwrap();
    drop(client);

    let text = collect_finalized_terminal_log(&fabric, accepted);
    assert!(text.contains(accepted));
    assert!(
        !text.contains(rejected),
        "rejected input was recorded as if the daemon had accepted it"
    );
}

#[test]
fn terminal_stream_capture_is_opt_in_and_records_exact_bytes() {
    let temporary = TempDir::new().unwrap();
    let fabric = start_audited_fabric(&temporary, "terminal_stream = true\n");
    // `stty -echo` so the input bytes can only appear in the log via the
    // input direction, not echoed back through output.
    let command = "stty -echo; read value; printf 'got:%s' \"$value\"";
    let text = run_terminal_job_and_collect_log(&fabric, "streamed", command, b"secret-word\n");

    assert!(text.contains("\"terminal_stream\":true"));
    let (input, dropped) = terminal_stream_bytes(&text, command, "input");
    assert_eq!(dropped, 0);
    assert_eq!(input, b"secret-word\n");
    let (output, _) = terminal_stream_bytes(&text, command, "output");
    assert!(
        String::from_utf8_lossy(&output).contains("got:secret-word"),
        "output stream not captured: {:?}",
        String::from_utf8_lossy(&output)
    );
    // Lifecycle records are still present alongside the stream.
    assert!(text.contains("\"route\":\"shell_terminal\""));
    assert!(text.contains("\"shell_finished\""));
}

#[test]
fn terminal_stream_capture_honours_its_byte_budget() {
    let temporary = TempDir::new().unwrap();
    let fabric = start_audited_fabric(
        &temporary,
        "terminal_stream = true\nterminal_stream_max_bytes = 100\n",
    );
    // Emits well over the budget.
    let command = "head -c 5000 /dev/zero | tr '\\0' x";
    let text = run_terminal_job_and_collect_log(&fabric, "budgeted", command, b"");

    let (output, dropped) = terminal_stream_bytes(&text, command, "output");
    assert_eq!(output.len(), 100, "recorded more than the budget");
    assert!(output.iter().all(|byte| *byte == b'x'));
    assert!(
        dropped >= 4900,
        "summary under-reports dropped bytes: {dropped}"
    );
    // The job's completion is recorded after the stream summary.
    let summary_at = text.find("\"direction\":\"summary\"").unwrap();
    let finished_at = text.rfind("\"shell_finished\"").unwrap();
    assert!(summary_at < finished_at);
}

#[test]
fn terminating_an_active_process_finalizes_stream_before_completion() {
    let temporary = TempDir::new().unwrap();
    let fabric = start_audited_fabric(&temporary, "terminal_stream = true\n");
    let mut client = connect_when_ready(&fabric.socket);
    let session = client
        .create(SessionCreation {
            name: "terminated-stream".into(),
            model: model("local"),
            cwd: std::env::temp_dir(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let command = "printf capture-ready; cat";
    let ticket = client
        .pty_start(
            session.descriptor.id.clone(),
            command.into(),
            PtySize {
                rows: 24,
                columns: 80,
            },
            Some("xterm-256color".into()),
        )
        .unwrap();
    let (mut proxy, mut proxy_input, mut proxy_output) =
        spawn_pty_proxy(&fabric.state, &fabric.socket, &ticket.ticket);
    assert_eq!(
        read_server_frame(&mut proxy_output).unwrap(),
        ServerPtyFrame::Ready
    );
    loop {
        match read_server_frame(&mut proxy_output).unwrap() {
            ServerPtyFrame::Output { bytes, .. }
                if String::from_utf8_lossy(&bytes).contains("capture-ready") =>
            {
                break;
            }
            ServerPtyFrame::Output { .. } => {}
            frame => panic!("unexpected PTY frame before capture was ready: {frame:?}"),
        }
    }
    write_client_frame(&mut proxy_input, &ClientPtyFrame::Close).unwrap();
    assert_eq!(
        read_server_frame(&mut proxy_output).unwrap(),
        ServerPtyFrame::Detached
    );
    drop(proxy_input);
    assert!(proxy.wait().unwrap().success());

    client.pty_close(session.descriptor.id).unwrap();
    client.close(Some("terminated-stream".into())).unwrap();
    drop(client);

    let text = collect_finalized_terminal_log(&fabric, command);
    let mut saw_stream = false;
    let mut saw_finished = false;
    for line in text.lines() {
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        let Some(event_type) = value
            .pointer("/body/event/type")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        match event_type {
            "terminal_stream" => {
                assert!(!saw_finished, "stream bytes were recorded after completion");
                saw_stream = true;
            }
            "shell_finished" => saw_finished = true,
            _ => {}
        }
    }
    assert!(saw_stream, "active process produced no captured output");
    assert!(saw_finished, "terminated process has no completion record");
}

/// F6: an audit service that accepts records for most sessions but never
/// acknowledges a record containing `STALL` (or, once `stall_all` is set,
/// anything). A withheld reply keeps the connection open, as a hung peer
/// would.
fn start_withholding_audit_service(
    socket: &Path,
    stall_all: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        for (index, stream) in listener.incoming().flatten().enumerate() {
            let stall_all = std::sync::Arc::clone(&stall_all);
            thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut sequence = 0;
                for line in BufReader::new(stream).lines() {
                    let Ok(line) = line else { return };
                    if stall_all.load(Ordering::SeqCst) || line.contains("STALL") {
                        continue;
                    }
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    sequence += 1;
                    let reply = match request["request"].as_str().unwrap() {
                        "open" => serde_json::json!({
                            "response": "opened",
                            "protocol_version": xshell_audit::AUDIT_PROTOCOL_VERSION,
                            "session_id": format!("fake-{index}"),
                            "signing_key_id": "fake",
                        }),
                        "append" => serde_json::json!({
                            "response": "ack", "sequence": sequence, "record_hash": "h",
                        }),
                        _ => serde_json::json!({
                            "response": "closed",
                            "checkpoint": {
                                "body": {
                                    "format_version": 1, "session_id": format!("fake-{index}"),
                                    "checkpoint_sequence": 0, "previous_checkpoint_hash": "",
                                    "sequence": sequence, "daemon_timestamp_unix_ms": 0,
                                    "chain_head": "", "signing_key_id": "fake",
                                    "final_checkpoint": true,
                                },
                                "blinding_nonce": "", "witness": {"scheme": "", "commitment": ""},
                                "signature": "", "checkpoint_hash": "",
                            },
                        }),
                    };
                    if writeln!(writer, "{reply}").is_err() {
                        return;
                    }
                }
            });
        }
    });
}

#[test]
fn f6_a_hung_audit_peer_cannot_freeze_other_sessions_control_or_shutdown() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    let temporary = TempDir::new().unwrap();
    let audit_socket = temporary.path().join("audit.sock");
    let stall_all = std::sync::Arc::new(AtomicBool::new(false));
    start_withholding_audit_service(&audit_socket, std::sync::Arc::clone(&stall_all));

    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config_path = temporary.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[audit]\nenabled = true\nrequired = true\nsocket = {:?}\nack_timeout_ms = 2000\n",
            audit_socket.to_str().unwrap()
        ),
    )
    .unwrap();
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .args(["--config", config_path.to_str().unwrap()])
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let create = |client: &mut SessionClient, name: &str| {
        client
            .create(SessionCreation {
                name: name.into(),
                model: model("local"),
                cwd: temporary.path().into(),
                persistence: PersistenceMode::Daemon,
                visibility: Visibility::Fabric,
                history: Vec::new(),
                tools: Default::default(),
                shell: Default::default(),
                skills: Vec::new(),
            })
            .unwrap()
            .descriptor
            .id
    };
    let mut stalled_client = connect_when_ready(&socket);
    let stalled = create(&mut stalled_client, "stalled");
    let mut other_client = connect_when_ready(&socket);
    let other = create(&mut other_client, "other");

    // The stalled session's input record is never acknowledged.
    let marker = temporary.path().join("must-not-exist");
    let command = format!("echo STALL > {}", marker.display());
    let started = Instant::now();
    let (stalled_done, stalled_result) = mpsc::channel();
    thread::spawn(move || {
        let result =
            stalled_client.submit(stalled, TurnInput::Shell { command }, ApprovalPolicy::Ask);
        stalled_done
            .send(result.map_err(|error| format!("{error:#}")))
            .unwrap();
    });
    thread::sleep(Duration::from_millis(100));

    // Meanwhile another session runs a command and the controller answers.
    let (other_done, other_result) = mpsc::channel();
    let other_id = other.clone();
    thread::spawn(move || {
        let submitted = other_client.submit(
            other_id.clone(),
            TurnInput::Shell {
                command: "true".into(),
            },
            ApprovalPolicy::Ask,
        );
        let listed = other_client.list();
        other_done
            .send((
                submitted.is_ok(),
                listed.map(|sessions| sessions.len()).ok(),
            ))
            .unwrap();
    });
    let (submitted, listed) = other_result
        .recv_timeout(Duration::from_millis(1500))
        .expect("another session froze behind the stalled audit exchange");
    assert!(submitted);
    assert_eq!(listed, Some(2));

    // The stalled action is refused at its deadline and never runs.
    let error = stalled_result
        .recv_timeout(Duration::from_secs(8))
        .expect("the stalled session did not fail at its deadline")
        .unwrap_err();
    assert!(error.contains("required audit"), "{error}");
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert!(!marker.exists());

    // With the service hung entirely, shutdown still completes.
    stall_all.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let (exited, exit) = mpsc::channel();
    let pid = daemon.0.id() as libc::pid_t;
    // SAFETY: kill(2) has no memory-safety preconditions; the daemon child has not been reaped.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let mut child = std::mem::replace(&mut daemon.0, Command::new("true").spawn().unwrap());
    thread::spawn(move || exited.send(child.wait().unwrap()).unwrap());
    let status = exit
        .recv_timeout(Duration::from_secs(15))
        .expect("xshelld shutdown froze on the hung audit service");
    assert!(status.success(), "{status:?}");
    // One deadline for the open session's final record, plus slack.
    assert!(started.elapsed() < Duration::from_secs(8));
}

#[test]
fn daemon_clamps_requested_limits_to_its_ceiling_and_enforces_them() {
    let temporary = TempDir::new().unwrap();
    // One response that asks for a read-only tool; a second provider request
    // would be needed to finish, and the requested limits allow only one.
    let (base_url, _model_server) = serve_sse(vec![sse_tool_call(
        "call_1",
        "list_directory",
        serde_json::json!({"path": "."}),
    )]);
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config_path = temporary.path().join("config.toml");
    std::fs::write(
        &config_path,
        "[session_fabric.max_limits]\ntool_calls = 3\nwall_time = \"10m\"\n",
    )
    .unwrap();
    let _daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .args(["--config", config_path.to_str().unwrap()])
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "limited".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let requested = xshell_execution::TurnLimits {
        provider_requests: 1,
        ..xshell_execution::TurnLimits::relaxed()
    };
    client
        .submit_with_limits(
            session.descriptor.id.clone(),
            TurnInput::Agent {
                message: "look around".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
            Some(requested),
            None,
        )
        .unwrap();

    let mut after = 0;
    let mut started = None;
    let mut failure = None;
    let mut reason = None;
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::TurnStarted {
                    limits,
                    requested_limits,
                    ..
                } => started = Some((limits, requested_limits)),
                SessionEventKind::TurnFailed {
                    message,
                    reason: failure_reason,
                } => {
                    failure = Some(message);
                    reason = failure_reason;
                }
                SessionEventKind::TurnCompleted => panic!("the turn outran its limits"),
                _ => {}
            }
        }
        if failure.is_some() {
            break;
        }
    }

    let (applied, reported_request) = started.expect("no TurnStarted event");
    let applied = applied.expect("an agent turn reports its limits");
    // Each limit is lowered to the ceiling independently.
    assert_eq!(applied.provider_requests, 1);
    assert_eq!(applied.tool_calls, 3);
    assert_eq!(applied.wall_time, std::time::Duration::from_secs(600));
    assert_eq!(applied.shell_timeout, requested.shell_timeout);
    assert_eq!(reported_request, Some(requested));
    // The turn ran under the requested provider-request limit.
    let failure = failure.expect("the turn should exhaust its budget");
    assert!(
        failure.contains("exhausted its budget of 1 provider requests"),
        "{failure}"
    );
    assert_eq!(
        reason,
        Some(xshell_session::TurnFailureReason::BudgetExhausted)
    );
}

fn interactive() -> xshell_execution::ApprovalSource {
    xshell_execution::ApprovalSource::new(xshell_execution::Approver::Interactive)
}

/// Start xshelld with `config` as its configuration and `F23_ROUTED_KEY` and
/// `F23_UNROUTED_SECRET` in its environment.
fn f23_daemon(temporary: &TempDir, config: &str) -> (Daemon, PathBuf) {
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config_path = temporary.path().join("config.toml");
    std::fs::write(&config_path, config).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .args(["--config", config_path.to_str().unwrap()])
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .env("F23_ROUTED_KEY", "routed-key-value")
        .env("F23_UNROUTED_SECRET", "unrouted-secret-value")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (Daemon(child), socket)
}

fn f23_binding(base_url: &str, api_key_env: Option<&str>) -> ModelBinding {
    ModelBinding {
        profile_name: Some("router".into()),
        provider: "openai".into(),
        model: "fake-model".into(),
        base_url: base_url.into(),
        api_key_env: api_key_env.map(str::to_owned),
        api_key_command: false,
        max_history_bytes: None,
        context_tokens: None,
        reserve_output_tokens: None,
        vision: false,
        max_images: None,
        anthropic: Default::default(),
        openai: Default::default(),
        think: None,
        subagents: None,
    }
}

#[test]
fn f23_a_client_cannot_route_an_unconfigured_credential() {
    // A listener standing in for the attacker's endpoint. Nothing may
    // connect to it: every binding below that names it carries a credential
    // the daemon's configuration does not send there.
    let attacker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let attacker_url = format!("http://{}/v1", attacker.local_addr().unwrap());
    let temporary = TempDir::new().unwrap();
    let configured_url = "http://127.0.0.1:9/v1";
    let config = format!(
        "[models.router]\nprovider = \"openai\"\nmodel = \"fake-model\"\n\
base_url = \"{configured_url}\"\napi_key_env = \"F23_ROUTED_KEY\"\n"
    );
    let (daemon, socket) = f23_daemon(&temporary, &config);
    let mut client = connect_when_ready(&socket);
    let creation = |name: &str, model: ModelBinding| SessionCreation {
        name: name.into(),
        model,
        cwd: temporary.path().into(),
        persistence: PersistenceMode::Durable,
        visibility: Visibility::Fabric,
        history: vec![ChatMessage::system("test")],
        tools: Default::default(),
        shell: Default::default(),
        skills: Vec::new(),
    };

    // Creating a session that names an arbitrary variable is refused, and
    // so is a configured variable aimed at another endpoint.
    for binding in [
        f23_binding(&attacker_url, Some("F23_UNROUTED_SECRET")),
        f23_binding(&attacker_url, Some("F23_ROUTED_KEY")),
        f23_binding(configured_url, Some("F23_UNROUTED_SECRET")),
    ] {
        let error = client
            .create(creation("refused", binding))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no model profile"), "{error}");
        assert!(!error.contains("value"), "{error}");
    }

    // The same holds for updating an existing session.
    let session = client
        .create(creation("keyless", f23_binding(&attacker_url, None)))
        .unwrap();
    let session_id = session.descriptor.id.clone();
    let error = client
        .update(
            session_id.clone(),
            f23_binding(&attacker_url, Some("F23_UNROUTED_SECRET")),
            temporary.path().into(),
            vec![ChatMessage::system("test")],
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("no model profile"), "{error}");

    // The configured route is accepted.
    client
        .update(
            session_id.clone(),
            f23_binding(configured_url, Some("F23_ROUTED_KEY")),
            temporary.path().into(),
            vec![ChatMessage::system("test")],
        )
        .unwrap();
    drop(client);
    drop(daemon);

    // Restarted without that profile, the daemon still holds the saved
    // session's binding, and refuses to run a turn with it rather than
    // read and send the credential.
    let (_daemon, socket) = f23_daemon(&temporary, "");
    let mut client = connect_when_ready(&socket);
    client.attach(session_id.clone()).unwrap();
    client
        .submit(
            session_id.clone(),
            TurnInput::Agent {
                message: "hello".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    let mut after = 0;
    let mut failure = None;
    for _ in 0..100 {
        let batch = client.events(session_id.clone(), after, 500).unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::TurnFailed { message, .. } => failure = Some(message),
                SessionEventKind::TurnCompleted => panic!("the turn must not run"),
                _ => {}
            }
        }
        if failure.is_some() {
            break;
        }
    }
    let failure = failure.expect("the turn failed");
    assert!(failure.contains("no model profile"), "{failure}");

    attacker.set_nonblocking(true).unwrap();
    assert!(
        matches!(
            attacker.accept(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        ),
        "no request may reach an endpoint the daemon did not configure"
    );
}

#[test]
fn a_profile_credential_command_is_run_by_the_daemon_and_refreshed_on_a_401() {
    let temporary = TempDir::new().unwrap();
    // Prints token-1, token-2, ... on successive runs. The endpoint accepts
    // only token-2, so the first request is rejected and the daemon must
    // run the command again.
    let counter = temporary.path().join("runs");
    let script = format!(
        "n=$(cat {0} 2>/dev/null || echo 0); n=$((n + 1)); echo $n > {0}; echo token-$n",
        counter.display()
    );
    let (base_url, model_server) =
        common::serve_sse_checking_bearer("token-2", 2, sse_text("done"));
    let config = format!(
        "[models.gateway]\nprovider = \"openai\"\nmodel = \"fake-model\"\n\
base_url = \"{base_url}\"\napi_key_command = [\"/bin/sh\", \"-c\", {}]\n",
        serde_json::to_string(&script).unwrap()
    );
    let (_daemon, socket) = f23_daemon(&temporary, &config);
    let mut client = connect_when_ready(&socket);
    let binding = |base_url: &str, profile: &str| ModelBinding {
        profile_name: Some(profile.into()),
        api_key_command: true,
        ..f23_binding(base_url, None)
    };
    let creation = |name: &str, model: ModelBinding| SessionCreation {
        name: name.into(),
        model,
        cwd: temporary.path().into(),
        persistence: PersistenceMode::Durable,
        visibility: Visibility::Fabric,
        history: vec![ChatMessage::system("test")],
        tools: Default::default(),
        shell: Default::default(),
        skills: Vec::new(),
    };

    // The command runs only for its own profile and endpoint.
    for refused in [
        binding("http://127.0.0.1:9/v1", "gateway"),
        binding(&base_url, "other"),
    ] {
        let error = client
            .create(creation("refused", refused))
            .unwrap_err()
            .to_string();
        assert!(error.contains("credential command"), "{error}");
        assert!(
            !error.contains("/bin/sh") && !error.contains("token-"),
            "{error}"
        );
    }
    assert!(
        !counter.exists(),
        "a refused binding must not run the command"
    );

    let session = client
        .create(creation("gateway", binding(&base_url, "gateway")))
        .unwrap();
    let session_id = session.descriptor.id.clone();
    client
        .submit(
            session_id.clone(),
            TurnInput::Agent {
                message: "hello".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    let mut after = 0;
    let mut refreshes = Vec::new();
    let mut completed = false;
    for _ in 0..100 {
        let batch = client.events(session_id.clone(), after, 500).unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::CredentialRefreshed { profile, reason },
                } => refreshes.push((profile, reason)),
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                SessionEventKind::TurnCompleted => completed = true,
                _ => {}
            }
        }
        if completed {
            break;
        }
    }
    assert!(completed, "the turn did not complete");
    assert_eq!(model_server.join().unwrap(), ["token-1", "token-2"]);
    assert_eq!(
        refreshes,
        [
            ("gateway".to_owned(), "initial".to_owned()),
            ("gateway".to_owned(), "rejected".to_owned())
        ]
    );
    assert_eq!(std::fs::read_to_string(&counter).unwrap().trim(), "2");
}

/// Whether `pid` is still a child of `parent`, a zombie or not.
#[cfg(target_os = "linux")]
fn is_child_of(pid: i32, parent: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let rest = &stat[stat.rfind(')').unwrap() + 1..];
    rest.split_whitespace().nth(1) == Some(parent.to_string().as_str())
}

#[cfg(target_os = "linux")]
#[test]
fn f30_adopted_orphans_are_reaped() {
    // Each command leaves a short-lived background process behind and exits
    // with a status of its own. The orphan is adopted by the daemon, its
    // subreaper, and must be reaped; the command's status must still be
    // reported, so the reaper took nothing the daemon waits for.
    let temporary = TempDir::new().unwrap();
    let orphan = |name: &str, code: u8| {
        format!(
            "sh -c 'sleep 0.2 </dev/null >/dev/null 2>&1 & echo $! > {}'; exit {code}",
            temporary.path().join(name).display()
        )
    };
    let (base_url, model_server) = serve_sse(vec![
        sse_tool_call(
            "call_1",
            "run_shell",
            serde_json::json!({ "command": orphan("agent", 5) }),
        ),
        sse_text("done"),
    ]);
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_xshelld"))
            .arg("--no-user-config")
            .args(["--state-directory", state.to_str().unwrap()])
            .args(["--socket", socket.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let daemon_pid = daemon.0.id();
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "f30".into(),
            model: ModelBinding {
                profile_name: Some("fake".into()),
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                api_key_env: None,
                api_key_command: false,
                max_history_bytes: None,
                context_tokens: None,
                reserve_output_tokens: None,
                vision: false,
                max_images: None,
                anthropic: Default::default(),
                openai: Default::default(),
                think: None,
                subagents: None,
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let session_id = session.descriptor.id;
    let deadline = Instant::now() + Duration::from_secs(30);

    // A `$` command.
    client
        .submit(
            session_id.clone(),
            TurnInput::Shell {
                command: orphan("shell", 3),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    let mut after = 0;
    let mut shell_status = None;
    'shell: loop {
        assert!(Instant::now() < deadline, "the `$` command did not finish");
        let batch = client.events(session_id.clone(), after, 100).unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::ShellFinished { status, .. } => shell_status = Some(status),
                SessionEventKind::TurnCompleted => break 'shell,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
    }
    let shell_status = shell_status.expect("the `$` command reported no status");
    assert!(shell_status.contains('3'), "`$` status: {shell_status}");

    // An agent `run_shell` command.
    let turn_id = client
        .submit(
            session_id.clone(),
            TurnInput::Agent {
                message: "run the tool".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    let mut tool_result = None;
    'agent: loop {
        assert!(Instant::now() < deadline, "the agent turn did not finish");
        let batch = client.events(session_id.clone(), after, 100).unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ApprovalRequested { call, .. },
                } => client
                    .approve(
                        session_id.clone(),
                        turn_id.clone(),
                        call.id,
                        ApprovalDecision::Approve,
                        interactive(),
                    )
                    .unwrap(),
                SessionEventKind::Execution {
                    event: ExecutionEvent::ToolResult { result, .. },
                } => tool_result = Some(result),
                SessionEventKind::TurnCompleted => break 'agent,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
    }
    let tool_result = tool_result.expect("the run_shell call reported no result");
    assert!(
        tool_result.contains("exit status: 5"),
        "run_shell result: {tool_result}"
    );
    model_server.join().unwrap();

    // A PTY job.
    let ticket = client
        .pty_start(
            session_id.clone(),
            orphan("pty", 7),
            PtySize {
                rows: 24,
                columns: 80,
            },
            Some("xterm-256color".into()),
        )
        .unwrap();
    let (mut proxy, proxy_input, mut proxy_output) =
        spawn_pty_proxy(&state, &socket, &ticket.ticket);
    assert_eq!(
        read_server_frame(&mut proxy_output).unwrap(),
        ServerPtyFrame::Ready
    );
    let pty_status = loop {
        match read_server_frame(&mut proxy_output).unwrap() {
            ServerPtyFrame::Exit(status) => break status,
            ServerPtyFrame::Output { .. } => {}
            frame => panic!("unexpected PTY frame: {frame:?}"),
        }
    };
    drop(proxy_input);
    assert!(proxy.wait().unwrap().success());
    assert!(pty_status.contains('7'), "PTY status: {pty_status}");

    // Every orphan has exited by now or soon will, and is then reaped.
    let orphans: Vec<i32> = ["shell", "agent", "pty"]
        .iter()
        .map(|name| wait_for_pid(&temporary.path().join(name)))
        .collect();
    let reaped_by = Instant::now() + Duration::from_secs(10);
    while orphans.iter().any(|&pid| is_child_of(pid, daemon_pid)) {
        assert!(
            Instant::now() < reaped_by,
            "an adopted orphan is still the daemon's child (a zombie): {orphans:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    drop(daemon);
}

fn shell_creation(name: &str, cwd: &Path, shell: ShellContainment) -> SessionCreation {
    SessionCreation {
        name: name.into(),
        model: model("local"),
        cwd: cwd.into(),
        persistence: PersistenceMode::Daemon,
        visibility: Visibility::Fabric,
        history: Vec::new(),
        tools: Default::default(),
        shell,
        skills: Vec::new(),
    }
}

#[test]
fn a_session_asking_for_an_isolated_shell_is_checked_then_refused_until_enforced() {
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().join("work");
    std::fs::create_dir_all(work.join("repo")).unwrap();
    std::fs::create_dir_all(temporary.path().join("elsewhere")).unwrap();
    let (_daemon, socket) = f23_daemon(
        &temporary,
        &format!(
            "[session_fabric.shell]\nallowed_roots = [\"{}\"]\n",
            work.display()
        ),
    );
    let mut client = connect_when_ready(&socket);
    let isolated = |roots: &[&Path], network: ShellNetwork| {
        ShellContainment::Isolated(IsolatedShell {
            roots: roots.iter().map(|root| root.to_path_buf()).collect(),
            network,
            ..IsolatedShell::default()
        })
    };
    let refused = |client: &mut SessionClient, shell: ShellContainment| {
        let error = client
            .create(shell_creation("contained", &work.join("repo"), shell))
            .unwrap_err();
        format!("{error:#}")
    };

    // The request is checked against the operator's bounds first, so a
    // client learns what is wrong with it.
    let outside = refused(
        &mut client,
        isolated(
            &[&work.join("repo"), &temporary.path().join("elsewhere")],
            ShellNetwork::None,
        ),
    );
    assert!(outside.contains("outside the directories"), "{outside}");
    let network = refused(
        &mut client,
        isolated(&[&work.join("repo")], ShellNetwork::Full),
    );
    assert!(
        network.contains("network access up to \"none\", not \"full\""),
        "{network}"
    );
    // The daemon's own state may not be a root.
    let own_state = refused(
        &mut client,
        isolated(&[temporary.path()], ShellNetwork::None),
    );
    assert!(
        own_state.contains("outside the directories") || own_state.contains("own files"),
        "{own_state}"
    );

    // A request inside the bounds is still refused: nothing enforces it on
    // this host yet, and a session is never recorded as isolated while its
    // commands would run with full authority.
    let unenforced = refused(
        &mut client,
        isolated(&[&work.join("repo")], ShellNetwork::None),
    );
    assert!(
        unenforced.contains("cannot enforce an isolated shell yet"),
        "{unenforced}"
    );
    assert!(client.list().unwrap().is_empty());

    // An ambient session is created as before and reports no containment.
    let ambient = client
        .create(shell_creation(
            "plain",
            &work.join("repo"),
            ShellContainment::Ambient,
        ))
        .unwrap();
    assert!(ambient.descriptor.shell.is_ambient());
}

#[test]
fn a_host_that_requires_isolation_refuses_ambient_sessions_and_bad_bounds() {
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (_daemon, socket) = f23_daemon(
        &temporary,
        &format!(
            "[session_fabric.shell]\nminimum = \"isolated\"\nallowed_roots = [\"{}\"]\n",
            work.display()
        ),
    );
    let mut client = connect_when_ready(&socket);
    let error = client
        .create(shell_creation("plain", &work, ShellContainment::Ambient))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("requires an isolated shell"),
        "{error:#}"
    );

    // Requiring isolation without saying which roots are allowed is a
    // configuration error: the daemon does not start.
    let broken = TempDir::new().unwrap();
    let config = broken.path().join("config.toml");
    std::fs::write(&config, "[session_fabric.shell]\nminimum = \"isolated\"\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .args(["--config", config.to_str().unwrap()])
        .args([
            "--state-directory",
            broken.path().join("state").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("allowed_roots"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A daemon with one session whose turn is waiting for approval of
/// `printf approved`, submitted by the returned client.
struct WaitingApproval {
    _temporary: TempDir,
    _daemon: Daemon,
    socket: PathBuf,
    client: SessionClient,
    session_id: String,
    turn_id: String,
    call_id: String,
    after: u64,
    model_server: thread::JoinHandle<()>,
}

fn turn_waiting_for_approval() -> WaitingApproval {
    let tool_response = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
        "\"id\":\"call_1\",\"function\":{\"name\":\"run_shell\",",
        "\"arguments\":\"{\\\"command\\\":\\\"printf approved\\\"}\"}}]}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .to_owned();
    let final_response = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"finished\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .to_owned();
    let (base_url, model_server) = serve_sse(vec![tool_response, final_response]);
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let daemon = Daemon(child);
    let mut client = connect_when_ready(&socket);
    let session = client
        .create(SessionCreation {
            name: "approval-key".into(),
            model: ModelBinding {
                provider: "openai".into(),
                model: "fake-model".into(),
                base_url,
                ..model("fake")
            },
            cwd: temporary.path().into(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: vec![ChatMessage::system("test")],
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    let session_id = session.descriptor.id;
    let turn_id = client
        .submit(
            session_id.clone(),
            TurnInput::Agent {
                message: "use the tool".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Ask,
        )
        .unwrap();
    let mut after = 0;
    let call_id = loop {
        let batch = client.events(session_id.clone(), after, 500).unwrap();
        let mut requested = None;
        for event in batch.events {
            after = event.sequence;
            match event.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ApprovalRequested { call, .. },
                } => requested = Some(call.id),
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
        if let Some(call_id) = requested {
            break call_id;
        }
    };
    WaitingApproval {
        _temporary: temporary,
        _daemon: daemon,
        socket,
        client,
        session_id,
        turn_id,
        call_id,
        after,
        model_server,
    }
}

/// Follow the turn to its end and return its tool results.
fn finish_turn(client: &mut SessionClient, session_id: &str, mut after: u64) -> Vec<String> {
    let mut results = Vec::new();
    for _ in 0..100 {
        let batch = client.events(session_id.to_owned(), after, 500).unwrap();
        for event in batch.events {
            after = event.sequence;
            match event.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ToolResult { result, .. },
                } => results.push(result),
                SessionEventKind::TurnCompleted => return results,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
    }
    panic!("the turn did not finish");
}

fn is_waiting_for_approval(client: &mut SessionClient, session_id: &str) -> bool {
    matches!(
        client
            .list()
            .unwrap()
            .into_iter()
            .find(|entry| entry.id == session_id)
            .unwrap()
            .activity,
        SessionActivity::AgentTurn {
            phase: xshell_session::AgentTurnPhase::WaitingApproval,
            ..
        }
    )
}

#[test]
fn f27_only_a_client_holding_the_turns_key_can_approve_its_calls() {
    let mut waiting = turn_waiting_for_approval();
    let key = waiting
        .client
        .approval_key(&waiting.turn_id)
        .expect("the submitting client holds the turn's key")
        .to_owned();
    // The submitter goes away. Another connection attaches the session, as
    // a reattaching user would, and as a process started by the agent could.
    waiting.client.detach().unwrap();
    let mut other = connect_when_ready(&waiting.socket);
    other.attach(waiting.session_id.clone()).unwrap();
    let answer = |client: &mut SessionClient, decision| {
        client.approve(
            waiting.session_id.clone(),
            waiting.turn_id.clone(),
            waiting.call_id.clone(),
            decision,
            interactive(),
        )
    };

    let refused = answer(&mut other, ApprovalDecision::Approve).unwrap_err();
    assert!(
        refused.is::<xshell_session::ApprovalUnauthorized>(),
        "{refused:#}"
    );
    assert!(is_waiting_for_approval(&mut other, &waiting.session_id));

    // A wrong key is refused whatever the decision.
    other.set_approval_key(waiting.turn_id.clone(), "0".repeat(key.len()));
    for decision in [ApprovalDecision::Approve, ApprovalDecision::Deny] {
        let refused = answer(&mut other, decision).unwrap_err();
        assert!(
            refused.is::<xshell_session::ApprovalUnauthorized>(),
            "{refused:#}"
        );
    }
    assert!(is_waiting_for_approval(&mut other, &waiting.session_id));

    // The refusals did not use up the prompt: with the key, it is answered.
    other.set_approval_key(waiting.turn_id.clone(), key);
    answer(&mut other, ApprovalDecision::Approve).unwrap();
    let results = finish_turn(&mut other, &waiting.session_id, waiting.after);
    assert!(results.iter().any(|result| result.contains("approved")));
    waiting.model_server.join().unwrap();
}

#[test]
fn f27_a_client_without_the_key_can_deny_a_call() {
    let mut waiting = turn_waiting_for_approval();
    waiting.client.detach().unwrap();
    let mut other = connect_when_ready(&waiting.socket);
    other.attach(waiting.session_id.clone()).unwrap();
    assert!(other.approval_key(&waiting.turn_id).is_none());
    other
        .approve(
            waiting.session_id.clone(),
            waiting.turn_id.clone(),
            waiting.call_id.clone(),
            ApprovalDecision::Deny,
            interactive(),
        )
        .unwrap();
    let results = finish_turn(&mut other, &waiting.session_id, waiting.after);
    assert!(!results.iter().any(|result| result.contains("approved")));
    waiting.model_server.join().unwrap();
}

#[test]
fn a_running_turn_takes_a_steering_message_from_the_client_that_started_it() {
    let mut waiting = turn_waiting_for_approval();
    // The submitter steers while the call waits; the engine takes the
    // message before its next request.
    waiting
        .client
        .steer(
            waiting.session_id.clone(),
            waiting.turn_id.clone(),
            "print it twice".into(),
        )
        .unwrap();
    // An empty message, or one for a turn that is not running, is refused.
    assert!(
        waiting
            .client
            .steer(
                waiting.session_id.clone(),
                waiting.turn_id.clone(),
                " ".into()
            )
            .is_err()
    );
    assert!(
        waiting
            .client
            .steer(
                waiting.session_id.clone(),
                "no-such-turn".into(),
                "x".into()
            )
            .is_err()
    );
    // Without the turn's key, no client can steer it.
    let key = waiting
        .client
        .approval_key(&waiting.turn_id)
        .unwrap()
        .to_owned();
    waiting
        .client
        .set_approval_key(waiting.turn_id.clone(), "0".repeat(key.len()));
    let refused = waiting
        .client
        .steer(
            waiting.session_id.clone(),
            waiting.turn_id.clone(),
            "something else".into(),
        )
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("only the client"),
        "{refused:#}"
    );
    waiting
        .client
        .set_approval_key(waiting.turn_id.clone(), key);

    waiting
        .client
        .approve(
            waiting.session_id.clone(),
            waiting.turn_id.clone(),
            waiting.call_id.clone(),
            ApprovalDecision::Approve,
            interactive(),
        )
        .unwrap();
    let mut after = waiting.after;
    let mut steered = Vec::new();
    'follow: for _ in 0..100 {
        let batch = waiting
            .client
            .events(waiting.session_id.clone(), after, 500)
            .unwrap();
        for event in batch.events {
            after = event.sequence;
            match event.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::Steered { message },
                } => steered.push(message),
                SessionEventKind::TurnCompleted => break 'follow,
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
    }
    assert_eq!(steered, ["print it twice"]);
    // The message is in the session's history, after the tool result.
    let snapshot = waiting.client.snapshot(waiting.session_id.clone()).unwrap();
    let position = snapshot
        .history
        .iter()
        .position(|message| message.content == "print it twice")
        .expect("the steering message is in the history");
    assert_eq!(
        snapshot.history[position - 1].role,
        xshell_core::MessageRole::Tool
    );
    waiting.model_server.join().unwrap();
}
