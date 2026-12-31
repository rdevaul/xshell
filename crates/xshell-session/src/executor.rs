//! Running a session's shell commands through an executor
//! (docs/fabric-executor-design.md, stage E2).
//!
//! With `[session_fabric.executor] enabled = true` the daemon does not
//! start an agent's shell commands itself. It starts a relay, which hands
//! the command to an executor and copies its streams, so everything the
//! engine does after spawning (bounded output, the time limit,
//! cancellation) applies as before.
//!
//! In this stage the executor's account is the daemon's own. The daemon
//! uses an executor that already answers on the socket, and otherwise
//! starts one as its child, so turning this on needs nothing installed.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use xshell_execution::{ShellAssurance, ShellRunner};

/// How long an executor the daemon starts has to answer.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// `[session_fabric.executor]`. Off by default.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutorConfig {
    /// Run agent shell commands through an executor.
    pub enabled: bool,
    /// The executor's socket. Defaults to `executor.sock` in the daemon's
    /// state directory.
    pub socket: Option<PathBuf>,
    /// The `xshell-executor` program. Defaults to the one beside `xshelld`.
    pub program: Option<PathBuf>,
}

/// Starts a session's shell commands through an executor.
#[derive(Debug, Clone)]
pub struct ExecutorRunner {
    program: PathBuf,
    socket: PathBuf,
    owner_uid: u32,
}

impl ShellRunner for ExecutorRunner {
    fn assurance(&self) -> ShellAssurance {
        // An executor changes who runs the command, not what it can reach.
        ShellAssurance::Ambient
    }

    fn command(&self, _shell: &Path, command: &str, cwd: &Path) -> Result<tokio::process::Command> {
        let mut relay = tokio::process::Command::new(&self.program);
        // The shell is the executor's own, and the executor enters the
        // directory: the relay is not started in it, since the daemon may
        // not be able to enter it.
        relay
            .arg("relay")
            .arg("--socket")
            .arg(&self.socket)
            .arg("--expect-uid")
            .arg(self.owner_uid.to_string())
            .arg("--cwd")
            .arg(cwd)
            .arg("--")
            .arg(command)
            .current_dir("/");
        Ok(relay)
    }
}

/// An executor the daemon started, ended with it.
#[derive(Debug)]
pub struct ManagedExecutor {
    child: std::process::Child,
}

impl Drop for ManagedExecutor {
    fn drop(&mut self) {
        // Asked to stop, an executor ends its commands and exits. It would
        // do the same on noticing the daemon gone.
        // SAFETY: kill(2) takes no pointers; the pid is this daemon's own
        // child, which it has not yet waited for.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let _ = self.child.wait();
    }
}

/// Whether an executor run by `uid` answers at `socket`.
fn answers(socket: &Path, uid: u32) -> bool {
    UnixStream::connect(socket)
        .ok()
        .and_then(|stream| xshell_platform::peer_uid(&stream).ok())
        == Some(uid)
}

/// The `xshell-executor` installed beside this program.
fn sibling_program() -> Result<PathBuf> {
    let own = std::env::current_exe().context("cannot find this program's own path")?;
    let directory = own
        .parent()
        .context("this program's path has no directory")?;
    Ok(directory.join("xshell-executor"))
}

/// What a daemon with executors on uses.
#[derive(Debug)]
pub struct Prepared {
    /// How its sessions' shell commands are started.
    pub runner: Arc<dyn ShellRunner>,
    /// The executor the daemon started, if none was already answering. It
    /// is ended when this is dropped.
    pub managed: Option<ManagedExecutor>,
}

/// The runner for this daemon's sessions under `config`. `None` when
/// executors are off.
pub fn prepare(config: &ExecutorConfig, state_directory: &Path) -> Result<Option<Prepared>> {
    if !config.enabled {
        return Ok(None);
    }
    let own = xshell_platform::effective_uid();
    if own == 0 {
        bail!(
            "session_fabric.executor is enabled, but this daemon runs as root and an executor \
             refuses to; run xshelld as an ordinary account"
        );
    }
    let program = match &config.program {
        Some(program) => program.clone(),
        None => sibling_program()?,
    };
    if !program.is_file() {
        bail!(
            "session_fabric.executor is enabled, but {} does not exist; install xshell-executor \
             beside xshelld or set session_fabric.executor.program",
            program.display()
        );
    }
    let socket = config
        .socket
        .clone()
        .unwrap_or_else(|| state_directory.join("executor.sock"));
    let runner: Arc<dyn ShellRunner> = Arc::new(ExecutorRunner {
        program: program.clone(),
        socket: socket.clone(),
        owner_uid: own,
    });
    // An executor this account already runs is used as it is.
    if answers(&socket, own) {
        return Ok(Some(Prepared {
            runner,
            managed: None,
        }));
    }
    let mut serve = std::process::Command::new(&program);
    serve
        .arg("serve")
        .arg("--socket")
        .arg(&socket)
        .arg("--service-uid")
        .arg(own.to_string())
        .arg("--exit-with-parent")
        .arg(std::process::id().to_string())
        .stdin(Stdio::null());
    // The daemon waits for this child itself, so its orphan reaper leaves
    // it alone.
    let mut child =
        xshell_platform::children::spawn_waited(|| serve.spawn(), |child| Some(child.id()))
            .with_context(|| format!("cannot start {}", program.display()))?;
    let deadline = Instant::now() + START_TIMEOUT;
    while !answers(&socket, own) {
        if let Some(status) = child.try_wait()? {
            bail!("the executor exited as it started ({status})");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "the executor did not answer at {} within {} seconds",
                socket.display(),
                START_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(Some(Prepared {
        runner,
        managed: Some(ManagedExecutor { child }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runner_starts_a_relay_and_leaves_the_directory_to_the_executor() {
        let runner = ExecutorRunner {
            program: "/opt/xshell/xshell-executor".into(),
            socket: "/run/xshell/1000.sock".into(),
            owner_uid: 1000,
        };
        let command = runner
            .command(
                Path::new("/bin/zsh"),
                "-n looks like a flag",
                Path::new("/home/a/work"),
            )
            .unwrap();
        let command = command.as_std();
        assert_eq!(command.get_program(), "/opt/xshell/xshell-executor");
        let arguments: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_str().unwrap())
            .collect();
        assert_eq!(
            arguments,
            [
                "relay",
                "--socket",
                "/run/xshell/1000.sock",
                "--expect-uid",
                "1000",
                "--cwd",
                "/home/a/work",
                "--",
                "-n looks like a flag",
            ]
        );
        // Not the session's directory: the daemon may be unable to enter it.
        assert_eq!(command.get_current_dir(), Some(Path::new("/")));
        assert_eq!(runner.assurance(), ShellAssurance::Ambient);
    }

    #[test]
    fn executors_are_off_unless_configured() {
        let directory = tempfile::tempdir().unwrap();
        assert!(
            prepare(&ExecutorConfig::default(), directory.path())
                .unwrap()
                .is_none()
        );
        // Turned on with no program to run, the daemon says so and does
        // not start.
        let missing = ExecutorConfig {
            enabled: true,
            socket: None,
            program: Some(directory.path().join("absent")),
        };
        let error = prepare(&missing, directory.path()).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("does not exist") || message.contains("runs as root"),
            "{message}"
        );
    }
}
