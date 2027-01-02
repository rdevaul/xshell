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

/// Run `calls` (a tool name and its arguments each) as one agent turn,
/// one response per call, and return their results in order.
fn run_calls(socket: &Path, cwd: &Path, calls: &[(&str, serde_json::Value)]) -> Vec<String> {
    let mut responses: Vec<String> = calls
        .iter()
        .enumerate()
        .map(|(index, (tool, arguments))| {
            sse_tool_call(&format!("call_{}", index + 1), tool, arguments.clone())
        })
        .collect();
    responses.push(sse_text("done"));
    let (base_url, model_server) = serve_sse(responses);
    let mut client = connect_when_ready(socket);
    let session = client
        .create(SessionCreation {
            // One name per turn: a test may run several on one daemon.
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
                subagents: None,
            },
            cwd: cwd.into(),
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
            TurnInput::Agent {
                message: "run it".into(),
                images: Vec::new(),
            },
            ApprovalPolicy::Auto,
        )
        .unwrap();
    let mut after = 0;
    let mut results = Vec::new();
    for _ in 0..200 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ToolResult { result: text, .. },
                } => results.push(text),
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                SessionEventKind::TurnCompleted => {
                    model_server.join().unwrap();
                    assert_eq!(results.len(), calls.len(), "{results:?}");
                    return results;
                }
                _ => {}
            }
        }
    }
    panic!("the turn did not complete");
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

    let results = run_calls(
        &socket,
        &work,
        &[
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
        ],
    );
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
    assert!(results[0].contains("second line"), "{results:?}");
    assert!(results[1].contains("a.txt"), "{results:?}");
    assert!(
        results[2].contains("outside the current xshell working directory"),
        "{results:?}"
    );
    // The daemon used the executor it found.
    assert_eq!(executor_pid(&results[3]), external.0.id() as i32);

    external.0.kill().unwrap();
    external.0.wait().unwrap();
    // Longer than the daemon takes to notice an executor of its own gone.
    std::thread::sleep(Duration::from_secs(1));
    let after = run_calls(
        &socket,
        &work,
        &[("read_file", serde_json::json!({"path": "notes/a.txt"}))],
    );
    assert!(after[0].contains("no executor answers"), "{after:?}");
    assert!(!after[0].contains("line"), "{after:?}");
    // Nor does anything else write one.
    let after = run_calls(
        &socket,
        &work,
        &[(
            "write_file",
            serde_json::json!({"path": "late.txt", "content": "no"}),
        )],
    );
    assert!(after[0].contains("no executor answers"), "{after:?}");
    assert!(!work.join("late.txt").exists());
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
        let results = run_calls(
            &socket,
            &work,
            &[
                (
                    "run_shell",
                    serde_json::json!({"command": "echo \"executor=$PPID\""}),
                ),
                ("read_file", serde_json::json!({"path": "a.txt"})),
            ],
        );
        if results[1].contains("still readable") {
            break executor_pid(&results[0]);
        }
        assert!(
            Instant::now() < deadline,
            "the executor was not started again: {results:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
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
