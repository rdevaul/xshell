//! A daemon with `[session_fabric.executor]` on: the agent's shell commands
//! run through an executor the daemon starts for itself
//! (docs/fabric-executor-design.md, stage E2).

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

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The `xshell-executor` built beside `xshelld`, which is where a daemon
/// looks for it. `cargo test --workspace` builds it; a run of this package
/// alone may not have.
fn executor_program() -> Option<PathBuf> {
    let program = Path::new(env!("CARGO_BIN_EXE_xshelld"))
        .parent()?
        .join("xshell-executor");
    program.is_file().then_some(program)
}

/// Whether these tests can run: an executor refuses to run as root, and
/// the program has to have been built.
fn runnable() -> bool {
    if xshell_platform::effective_uid() == 0 {
        eprintln!("skipped: running as root, and an executor refuses to");
        return false;
    }
    if executor_program().is_none() {
        eprintln!("skipped: xshell-executor is not built; run cargo test --workspace");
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

/// Run `command` as one agent turn's `run_shell` call and return its result.
fn run_shell(socket: &Path, cwd: &Path, command: &str) -> String {
    let (base_url, model_server) = serve_sse(vec![
        sse_tool_call(
            "call_1",
            "run_shell",
            serde_json::json!({ "command": command }),
        ),
        sse_text("done"),
    ]);
    let mut client = connect_when_ready(socket);
    let session = client
        .create(SessionCreation {
            name: "executor".into(),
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
    let mut result = None;
    for _ in 0..100 {
        let batch = client
            .events(session.descriptor.id.clone(), after, 500)
            .unwrap();
        for record in batch.events {
            after = record.sequence;
            match record.event {
                SessionEventKind::Execution {
                    event: ExecutionEvent::ToolResult { result: text, .. },
                } => result = Some(text),
                SessionEventKind::TurnFailed { message, .. } => panic!("turn failed: {message}"),
                SessionEventKind::TurnCompleted => {
                    model_server.join().unwrap();
                    return result.expect("the turn completed without a tool result");
                }
                _ => {}
            }
        }
    }
    panic!("the turn did not complete");
}

#[test]
fn agent_shell_commands_run_under_the_daemons_own_executor() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().canonicalize().unwrap();
    let (child, socket) = daemon(&temporary, "[session_fabric.executor]\nenabled = true\n");
    let daemon = Daemon(child);
    // The shell's parent is what started it.
    let result = run_shell(
        &socket,
        &work,
        "echo \"executor=$PPID\"; ps -o comm= -p $PPID; pwd; exit 3",
    );
    assert!(result.contains("xshell-executor"), "{result}");
    assert!(result.contains(work.to_str().unwrap()), "{result}");
    assert!(
        result.starts_with(
            "exit status: 3
"
        ),
        "{result}"
    );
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
fn without_the_setting_the_daemon_starts_commands_itself() {
    if !runnable() {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let (child, socket) = daemon(&temporary, "");
    let _daemon = Daemon(child);
    let result = run_shell(&socket, temporary.path(), "ps -o comm= -p $PPID");
    assert!(result.contains("xshelld"), "{result}");
    assert!(!result.contains("xshell-executor"), "{result}");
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
        "[session_fabric.executor]\nenabled = true\nprogram = \"/nonexistent/xshell-executor\"\n",
    );
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not exist"), "{stderr}");
}
