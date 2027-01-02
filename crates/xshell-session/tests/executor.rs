//! The agent's shell commands run through an executor the daemon starts
//! for itself: this same program, run again as `xshelld executor serve`
//! (docs/fabric-executor-design.md, stages E2 to E2c).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use xshell_core::ChatMessage;
use xshell_execution::{ApprovalPolicy, ExecutionEvent};

mod common;
use common::{connect_when_ready, serve_sse, sse_text, sse_tool_call};
use xshell_session::{
    ModelBinding, PersistenceMode, SessionCreation, SessionEventKind, TurnInput, Visibility,
};

static NEXT_SESSION: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whether these tests can run: an executor refuses to run as root, so a
/// daemon run as root starts commands itself.
fn runnable() -> bool {
    if xshell_platform::effective_uid() == 0 {
        eprintln!("skipped: running as root, and an executor refuses to");
        return false;
    }
    true
}

fn alive(pid: i32) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

fn daemon(temporary: &TempDir, executor: &str) -> (Child, PathBuf) {
    let state = temporary.path().join("state");
    let socket = state.join("xshelld.sock");
    let config = temporary.path().join("config.toml");
    std::fs::write(
        &config,
        format!("[session_fabric]\nenabled = true\nmax_approval = \"auto\"\n\n{executor}"),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .args(["--config", config.to_str().unwrap()])
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    (child, socket)
}

/// A session in `cwd` whose model answers with `turns`: for each turn, its
/// tool calls (a tool name and arguments each), one response per call,
/// then a closing message.
fn open_session(
    socket: &Path,
    cwd: &Path,
    turns: &[&[(&str, serde_json::Value)]],
) -> anyhow::Result<(xshell_session::SessionClient, String)> {
    let mut responses = Vec::new();
    for calls in turns {
        for (index, (tool, arguments)) in calls.iter().enumerate() {
            responses.push(sse_tool_call(
                &format!("call_{}", index + 1),
                tool,
                arguments.clone(),
            ));
        }
        responses.push(sse_text("done"));
    }
    let (base_url, _model_server) = serve_sse(responses);
    let mut client = connect_when_ready(socket);
    let session = client.create(SessionCreation {
        // One name per session: a test may open several on one daemon.
        name: format!(
            "executor-{}",
            NEXT_SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ),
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
        cwd: cwd.into(),
        persistence: PersistenceMode::Durable,
        visibility: Visibility::Fabric,
        history: vec![ChatMessage::system("test")],
        tools: Default::default(),
        shell: Default::default(),
        skills: Vec::new(),
    })?;
    Ok((client, session.descriptor.id))
}

/// Run the session's next turn and return its tool results in order, or
/// the error the daemon refused the turn with.
fn turn(
    client: &mut xshell_session::SessionClient,
    session_id: &str,
) -> anyhow::Result<Vec<String>> {
    client.submit(
        session_id.to_owned(),
        TurnInput::Agent {
            message: "run it".into(),
            images: Vec::new(),
        },
        ApprovalPolicy::Auto,
    )?;
    let mut after = 0;
    let mut results = Vec::new();
    for _ in 0..200 {
        let batch = client.events(session_id.to_owned(), after, 500)?;
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ToolResult { result: text, .. },
                } => results.push(text),
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                SessionEventKind::TurnCompleted => return Ok(results),
                _ => {}
            }
        }
    }
    panic!("the turn did not complete");
}

/// Run `calls` (a tool name and its arguments each) as one agent turn of a
/// new session, one response per call, and return their results in order.
fn run_calls(socket: &Path, cwd: &Path, calls: &[(&str, serde_json::Value)]) -> Vec<String> {
    let (mut client, session_id) = open_session(socket, cwd, &[calls]).unwrap();
    let results = turn(&mut client, &session_id).unwrap();
    assert_eq!(results.len(), calls.len(), "{results:?}");
    results
}

/// Run `commands` as one agent turn's `run_shell` calls.
fn run_turn(socket: &Path, cwd: &Path, commands: &[&str]) -> Vec<String> {
    let calls: Vec<_> = commands
        .iter()
        .map(|command| ("run_shell", serde_json::json!({ "command": command })))
        .collect();
    run_calls(socket, cwd, &calls)
}

fn run_shell(socket: &Path, cwd: &Path, command: &str) -> String {
    run_turn(socket, cwd, &[command]).remove(0)
}

fn end(pid: i32) {
    let status = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(20);
    while alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn executor_pid(result: &str) -> i32 {
    result
        .lines()
        .find_map(|line| line.trim().strip_prefix("executor="))
        .expect("the command's parent pid")
        .parse()
        .unwrap()
}

/// The file tools read what an executor opened for them and write through
/// it, and nothing else opens or writes a file. Here the executor is one the daemon found running, not
/// one it started, so the daemon does not start another: with it gone a
/// read fails, where a daemon opening files itself would have gone on
/// reading.
#[test]
fn read_only_tools_read_through_the_executor_and_fail_without_it() {
    use std::os::unix::fs::DirBuilderExt;
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().canonicalize().unwrap();
    std::fs::create_dir(work.join("notes")).unwrap();
    std::fs::write(work.join("notes/a.txt"), "first line\nsecond line\n").unwrap();
    // An executor already serving the socket the daemon will look at.
    let state = temporary.path().join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    let external = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .args(["executor", "serve", "--socket"])
        .arg(state.join("executor.sock"))
        .args([
            "--service-uid",
            &xshell_platform::effective_uid().to_string(),
        ])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut external = Daemon(external);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !state.join("executor.sock").exists() {
        assert!(Instant::now() < deadline, "the executor did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let (child, socket) = daemon(&temporary, "");
    let _daemon = Daemon(child);

    std::fs::write(
        work.join("pixel.png"),
        b"\x89PNG\r\n\x1a\nnot really an image",
    )
    .unwrap();
    let first: &[(&str, serde_json::Value)] = &[
        ("read_file", serde_json::json!({"path": "notes/a.txt"})),
        ("list_directory", serde_json::json!({"path": "notes"})),
        ("read_file", serde_json::json!({"path": "../outside"})),
        (
            "run_shell",
            serde_json::json!({"command": "echo \"executor=$PPID\""}),
        ),
        (
            "write_file",
            serde_json::json!({"path": "made/new.txt", "content": "written\n"}),
        ),
        (
            "edit_file",
            serde_json::json!({
                "path": "notes/a.txt",
                "old_string": "second",
                "new_string": "2nd",
            }),
        ),
        (
            "write_file",
            serde_json::json!({"path": "../outside", "content": "no"}),
        ),
    ];
    let second: &[(&str, serde_json::Value)] =
        &[("read_file", serde_json::json!({"path": "notes/a.txt"}))];
    let (mut client, session_id) = open_session(&socket, &work, &[first, second]).unwrap();
    let results = turn(&mut client, &session_id).unwrap();
    assert_eq!(results.len(), first.len(), "{results:?}");
    assert!(results[0].contains("second line"), "{results:?}");
    assert!(results[1].contains("a.txt"), "{results:?}");
    assert!(
        results[2].contains("outside the current xshell working directory"),
        "{results:?}"
    );
    // The daemon used the executor it found.
    assert_eq!(executor_pid(&results[3]), external.0.id() as i32);
    // The write tools write through the executor too.
    assert!(results[4].contains("created made/new.txt"), "{results:?}");
    assert_eq!(
        std::fs::read_to_string(work.join("made/new.txt")).unwrap(),
        "written\n"
    );
    assert!(results[5].contains("replaced 1 occurrence"), "{results:?}");
    assert_eq!(
        std::fs::read_to_string(work.join("notes/a.txt")).unwrap(),
        "first line\n2nd line\n"
    );
    assert!(
        results[6].contains("outside the current xshell working directory"),
        "{results:?}"
    );
    // What the person asks to see is opened through the executor as well:
    // a file by a relative path, an image, and a file outside the
    // session's directory, which a person may name.
    let viewed = client
        .view_source(session_id.clone(), "notes/a.txt".into())
        .unwrap();
    assert_eq!(viewed.content, "first line\n2nd line\n");
    assert_eq!(viewed.path, work.join("notes/a.txt"));
    let image = client
        .view_image(session_id.clone(), "pixel.png".into())
        .unwrap();
    assert_eq!(image.media_type, "image/png");
    let elsewhere = TempDir::new().unwrap();
    std::fs::write(elsewhere.path().join("other.txt"), "elsewhere\n").unwrap();
    let viewed = client
        .view_source(session_id.clone(), elsewhere.path().join("other.txt"))
        .unwrap();
    assert_eq!(viewed.content, "elsewhere\n");
    let missing = client
        .view_source(session_id.clone(), "notes/absent.txt".into())
        .unwrap_err();
    assert!(
        format!("{missing:#}").contains("cannot open view resource"),
        "{missing:#}"
    );

    external.0.kill().unwrap();
    external.0.wait().unwrap();
    // Longer than the daemon takes to notice an executor of its own gone.
    std::thread::sleep(Duration::from_secs(1));
    // Nothing else resolves the session's directory, so no turn starts;
    // nothing else opens a file a person asks for; and no session can be
    // made, since its directory cannot be resolved.
    let gone = |error: anyhow::Error| {
        let text = format!("{error:#}");
        assert!(text.contains("no executor answers"), "{text}");
    };
    gone(turn(&mut client, &session_id).unwrap_err());
    gone(
        client
            .view_source(session_id.clone(), "notes/a.txt".into())
            .unwrap_err(),
    );
    gone(
        client
            .view_image(session_id.clone(), "pixel.png".into())
            .unwrap_err(),
    );
    gone(open_session(&socket, &work, &[]).map(|_| ()).unwrap_err());
}

/// A session belongs to an account, and the daemon answers for it only to
/// that account. Here a stored session is given to another account, as if
/// that account had made it: this one does not see it, cannot reach it by
/// name or by ID, and is told of it what it is told of a session that never
/// was.
#[test]
fn a_session_of_another_account_does_not_exist_for_this_one() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().canonicalize().unwrap();
    let state = temporary.path().join("state/sessions.json");
    let (mut first, socket) = daemon(&temporary, "");
    let (client, theirs) = open_session(&socket, &work, &[]).unwrap();
    let (other, ours) = open_session(&socket, &work, &[]).unwrap();
    drop((client, other));
    first.kill().unwrap();
    first.wait().unwrap();

    // Give one of the two stored sessions to another account.
    let own = xshell_platform::effective_uid();
    let mut saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    assert_eq!(saved["sessions"].as_array().unwrap().len(), 2);
    saved["owners"] = serde_json::json!({ theirs.clone(): own + 1000 });
    std::fs::write(&state, serde_json::to_vec_pretty(&saved).unwrap()).unwrap();

    let (child, socket) = daemon(&temporary, "");
    let _second = Daemon(child);
    let mut client = connect_when_ready(&socket);
    // Listed: this account's session, and not the other.
    let listed: Vec<String> = client.list().unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(listed, std::slice::from_ref(&ours));
    let unknown = |error: anyhow::Error, what: &str| {
        let text = format!("{error:#}");
        assert!(text.contains("unknown session"), "{what}: {text}");
    };
    let never = "00000000-0000-4000-8000-000000000000".to_owned();
    for id in [&theirs, &never] {
        unknown(client.attach(id.clone()).unwrap_err(), "attach");
        unknown(client.switch(id.clone()).unwrap_err(), "switch");
        unknown(client.close(Some(id.clone())).unwrap_err(), "close");
        unknown(client.snapshot(id.clone()).unwrap_err(), "snapshot");
        unknown(client.events(id.clone(), 0, 0).unwrap_err(), "events");
        unknown(
            client
                .submit(
                    id.clone(),
                    TurnInput::Agent {
                        message: "run it".into(),
                        images: Vec::new(),
                    },
                    ApprovalPolicy::Auto,
                )
                .unwrap_err(),
            "submit",
        );
        unknown(
            client.view_source(id.clone(), "a.txt".into()).unwrap_err(),
            "view",
        );
        unknown(
            client.rename(id.clone(), "taken".into()).unwrap_err(),
            "rename",
        );
        unknown(client.pty_close(id.clone()).unwrap_err(), "pty close");
        unknown(
            client
                .complete_shell(id.clone(), "ls ".into(), 3)
                .unwrap_err(),
            "complete",
        );
    }
    // Its own session is there as ever.
    assert_eq!(client.attach(ours.clone()).unwrap().descriptor.id, ours);
    // And the other account's is untouched in the store.
    drop(client);
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    assert_eq!(saved["owners"][theirs.as_str()], own + 1000);
    assert_eq!(saved["sessions"].as_array().unwrap().len(), 2);
}

/// A daemon that is killed leaves its executor behind for a moment, still
/// answering. The daemon started next in the same state directory does not
/// take that one for an executor to use: it would be gone a moment later,
/// with nothing to start another. It starts its own.
#[test]
fn a_restarted_daemon_does_not_keep_the_executor_its_predecessor_left() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().canonicalize().unwrap();
    let (mut first_daemon, socket) = daemon(&temporary, "");
    let first = executor_pid(&run_shell(&socket, &work, "echo \"executor=$PPID\""));
    // Killed, with no chance to end its executor.
    first_daemon.kill().unwrap();
    first_daemon.wait().unwrap();
    let (child, socket) = daemon(&temporary, "");
    let _second_daemon = Daemon(child);
    // Longer than the first executor takes to notice its daemon has gone.
    std::thread::sleep(Duration::from_secs(1));
    let second = executor_pid(&run_shell(&socket, &work, "echo \"executor=$PPID\""));
    assert_ne!(second, first);
    assert!(!alive(first));
    assert!(alive(second));
}

/// An executor the daemon started is started again if it ends, so one
/// crash does not stop every later command and read.
#[test]
fn the_daemon_starts_its_own_executor_again_when_it_ends() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().canonicalize().unwrap();
    std::fs::write(work.join("a.txt"), "still readable\n").unwrap();
    let (mut child, socket) = daemon(&temporary, "");
    let first = executor_pid(&run_shell(&socket, &work, "echo \"executor=$PPID\""));
    end(first);

    // Within a moment, commands run and files are read again, under a new
    // executor.
    let deadline = Instant::now() + Duration::from_secs(20);
    let second = loop {
        // In the moment before the new executor answers, nothing can be
        // done in the session, not even making one.
        let calls: &[(&str, serde_json::Value)] = &[
            (
                "run_shell",
                serde_json::json!({"command": "echo \"executor=$PPID\""}),
            ),
            ("read_file", serde_json::json!({"path": "a.txt"})),
        ];
        let attempt = open_session(&socket, &work, &[calls])
            .and_then(|(mut client, session_id)| turn(&mut client, &session_id));
        match attempt {
            Ok(results) if results.len() == 2 && results[1].contains("still readable") => {
                break executor_pid(&results[0]);
            }
            other => {
                assert!(
                    Instant::now() < deadline,
                    "the executor was not started again: {other:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    assert_ne!(second, first);
    assert!(alive(second));

    // The new one ends with the daemon too, and the daemon said what it did.
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("starting it again"), "{stderr}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while alive(second) {
        assert!(
            Instant::now() < deadline,
            "the executor outlived its daemon"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What a command leaves running is a job, as when the daemon starts the
/// command itself: it is still there for the turn's next command, and it
/// ends with the turn.
#[test]
fn what_a_command_leaves_running_is_a_job_until_the_turn_ends() {
    if !runnable() {
        return;
    }
    for executor in ["", OFF] {
        let temporary = TempDir::new().unwrap();
        let pid_file = temporary.path().join("pid");
        let (child, socket) = daemon(&temporary, executor);
        let _daemon = Daemon(child);
        let results = run_turn(
            &socket,
            temporary.path(),
            &[
                &format!(
                    "sleep 600 >/dev/null 2>&1 </dev/null & echo $! > {}",
                    pid_file.display()
                ),
                &format!(
                    "kill -0 $(cat {}) && echo still-running",
                    pid_file.display()
                ),
            ],
        );
        assert!(results[0].starts_with("exit status: 0\n"), "{results:?}");
        assert!(results[0].contains("still running, as job"), "{results:?}");
        assert!(results[1].contains("still-running"), "{results:?}");
        let left: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while alive(left) {
            assert!(
                Instant::now() < deadline,
                "the job outlived its turn (executor: {})",
                executor.is_empty()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A background process that still holds the command's output is ended
/// after the engine's grace, with a note, through an executor as without.
#[test]
fn a_background_process_holding_the_output_is_ended_with_a_note() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let (child, socket) = daemon(&temporary, "");
    let _daemon = Daemon(child);
    let result = run_shell(&socket, temporary.path(), "sleep 600 & echo started");
    assert!(result.contains("started"), "{result}");
    assert!(
        result.contains("background processes still held its output"),
        "{result}"
    );
}

const OFF: &str = "[session_fabric.executor]\nenabled = false\n";

#[test]
fn agent_shell_commands_run_under_the_daemons_own_executor() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().canonicalize().unwrap();
    // No setting at all: an executor is the default.
    let (child, socket) = daemon(&temporary, "");
    let daemon = Daemon(child);
    // The shell's parent is what started it.
    let result = run_shell(
        &socket,
        &work,
        "echo \"executor=$PPID\"; ps -o args= -p $PPID; pwd; exit 3",
    );
    assert!(result.starts_with("exit status: 3\n"), "{result}");
    assert!(result.contains("executor serve"), "{result}");
    assert!(result.contains(work.to_str().unwrap()), "{result}");
    let executor: i32 = result
        .lines()
        .find_map(|line| line.trim().strip_prefix("executor="))
        .expect("the command's parent pid")
        .parse()
        .unwrap();
    assert!(alive(executor));

    // The executor does not outlive the daemon that started it, however
    // the daemon ends.
    drop(daemon);
    let deadline = Instant::now() + Duration::from_secs(20);
    while alive(executor) {
        assert!(
            Instant::now() < deadline,
            "the executor outlived its daemon"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn turned_off_the_daemon_starts_commands_itself_and_says_it_is_deprecated() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let (mut child, socket) = daemon(&temporary, OFF);
    let result = run_shell(&socket, temporary.path(), "ps -o args= -p $PPID");
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(result.contains("xshelld"), "{result}");
    assert!(!result.contains("executor serve"), "{result}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("DEPRECATED"), "{stderr}");
    assert!(stderr.contains("enabled is false"), "{stderr}");
}

/// The default says nothing about deprecation.
#[test]
fn a_daemon_using_an_executor_prints_no_deprecation() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let (mut child, socket) = daemon(&temporary, "");
    run_shell(&socket, temporary.path(), "true");
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("DEPRECATED"), "{stderr}");
}

#[test]
fn a_daemon_that_cannot_start_its_executor_does_not_start() {
    if xshell_platform::effective_uid() == 0 {
        eprintln!("skipped: as root the daemon refuses for another reason");
        return;
    }
    let temporary = TempDir::new().unwrap();
    let (child, _socket) = daemon(
        &temporary,
        "[session_fabric.executor]\nprogram = \"/nonexistent/xshell-executor\"\n",
    );
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not exist"), "{stderr}");
}
