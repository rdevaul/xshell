//! Running a session's shell commands through an executor
//! (docs/fabric-executor-design.md, stages E2 to E2c).
//!
//! The daemon does not start an agent's shell commands itself. It starts a
//! relay, which hands the command to an executor and copies its streams,
//! so everything the engine does after spawning (bounded output, the time
//! limit, cancellation, jobs) applies as before.
//!
//! In this stage the executor's account is the daemon's own. The daemon
//! uses an executor that already answers on the socket, and otherwise
//! starts one as its child: this same program, run again as
//! `xshelld executor serve`, so nothing else has to be installed.
//!
//! Starting commands directly is deprecated and survives for three cases,
//! each announced when the daemon starts: a daemon that runs as root, a
//! program embedding the daemon that cannot be run again as an executor,
//! and `enabled = false`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use xshell_execution::{ShellAssurance, ShellRunner};

/// How long an executor the daemon starts has to answer.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// `[session_fabric.executor]`. On unless turned off.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutorConfig {
    /// Run agent shell commands through an executor. Unset means yes.
    /// `false` keeps the deprecated direct path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The executor's socket. Defaults to `executor.sock` in the daemon's
    /// state directory.
    pub socket: Option<PathBuf>,
    /// An `xshell-executor` program to use. By default the daemon runs
    /// itself again as `xshelld executor`.
    pub program: Option<PathBuf>,
}

/// Starts a session's shell commands through an executor.
#[derive(Debug, Clone)]
pub struct ExecutorRunner {
    /// The executor's command line up to its mode: a program, and for the
    /// daemon's own built-in executor the `executor` that selects it.
    program: Vec<OsString>,
    socket: PathBuf,
    owner_uid: u32,
}

impl ShellRunner for ExecutorRunner {
    fn assurance(&self) -> ShellAssurance {
        // An executor changes who runs the command, not what it can reach.
        ShellAssurance::Ambient
    }

    fn command(&self, _shell: &Path, command: &str, cwd: &Path) -> Result<tokio::process::Command> {
        let (program, leading) = self
            .program
            .split_first()
            .context("the executor has no program")?;
        let mut relay = tokio::process::Command::new(program);
        // The shell is the executor's own, and the executor enters the
        // directory: the relay is not started in it, since the daemon may
        // not be able to enter it.
        relay
            .args(leading)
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

/// Opens a session's read-only tools' objects through an executor: the
/// executor opens the path as the person and hands over the descriptor, and
/// the daemon decides whether to read from it.
#[derive(Debug, Clone)]
pub struct ExecutorFiles {
    socket: PathBuf,
    owner_uid: u32,
}

impl xshell_execution::FileOpener for ExecutorFiles {
    fn open(
        &self,
        root: &Path,
        requested: &str,
        kind: xshell_execution::ObjectKind,
    ) -> Result<xshell_execution::Opened> {
        xshell_executor::open(
            &self.socket,
            self.owner_uid,
            &xshell_executor::OpenRequest {
                version: xshell_executor::PROTOCOL_VERSION,
                root: root.to_owned(),
                path: requested.to_owned(),
                kind,
            },
        )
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

/// Say, loudly, that this daemon starts commands itself, why, and how to
/// stop doing so.
fn deprecated(reason: &str, remedy: &str) {
    eprintln!(
        "xshelld: DEPRECATED: this daemon starts agent commands itself instead of through an \
         executor, because {reason}. Starting commands directly will be removed in a coming \
         release, and a daemon set up this way will then refuse to start. {remedy} \
         (docs/fabric-executor-design.md)"
    );
}

/// What a daemon with executors on uses.
#[derive(Debug)]
pub struct Prepared {
    /// How its sessions' shell commands are started.
    pub runner: Arc<dyn ShellRunner>,
    /// Who opens what its sessions' read-only tools read.
    pub files: Arc<dyn xshell_execution::FileOpener>,
    /// The executor the daemon started, if none was already answering. It
    /// is ended when this is dropped.
    pub managed: Option<ManagedExecutor>,
}

/// The runner for this daemon's sessions under `config`. `None` means the
/// deprecated direct path, which is announced here. `reenterable` says
/// that running this program again with `executor ...` reaches the
/// built-in executor.
pub fn prepare(
    config: &ExecutorConfig,
    state_directory: &Path,
    reenterable: bool,
) -> Result<Option<Prepared>> {
    if config.enabled == Some(false) {
        deprecated(
            "session_fabric.executor.enabled is false",
            "Remove that setting.",
        );
        return Ok(None);
    }
    let own = xshell_platform::effective_uid();
    if own == 0 {
        deprecated(
            "it runs as root, and an executor refuses to",
            "Run xshelld as an ordinary account.",
        );
        return Ok(None);
    }
    let program: Vec<OsString> = match &config.program {
        // A program the configuration names has to be there.
        Some(program) => {
            if !program.is_file() {
                bail!(
                    "session_fabric.executor.program is {}, which does not exist",
                    program.display()
                );
            }
            vec![program.clone().into_os_string()]
        }
        None if reenterable => vec![
            std::env::current_exe()
                .context("cannot find this program's own path")?
                .into_os_string(),
            "executor".into(),
        ],
        None => {
            deprecated(
                "the program that built it cannot be run again as an executor",
                "Set session_fabric.executor.program to an xshell-executor program.",
            );
            return Ok(None);
        }
    };
    let socket = config
        .socket
        .clone()
        .unwrap_or_else(|| state_directory.join("executor.sock"));
    let runner: Arc<dyn ShellRunner> = Arc::new(ExecutorRunner {
        program: program.clone(),
        socket: socket.clone(),
        owner_uid: own,
    });
    let files: Arc<dyn xshell_execution::FileOpener> = Arc::new(ExecutorFiles {
        socket: socket.clone(),
        owner_uid: own,
    });
    // An executor this account already runs is used as it is.
    if answers(&socket, own) {
        return Ok(Some(Prepared {
            runner,
            files,
            managed: None,
        }));
    }
    let mut serve = std::process::Command::new(&program[0]);
    serve
        .args(&program[1..])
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
            .with_context(|| format!("cannot start {}", Path::new(&program[0]).display()))?;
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
        files,
        managed: Some(ManagedExecutor { child }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runner_starts_a_relay_and_leaves_the_directory_to_the_executor() {
        let runner = ExecutorRunner {
            program: vec!["/opt/xshell/xshelld".into(), "executor".into()],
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
        assert_eq!(command.get_program(), "/opt/xshell/xshelld");
        let arguments: Vec<_> = command
            .get_args()
            .map(|argument| argument.to_str().unwrap())
            .collect();
        assert_eq!(
            arguments,
            [
                "executor",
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
    fn the_direct_path_is_kept_only_where_an_executor_cannot_be_used() {
        let directory = tempfile::tempdir().unwrap();
        // Turned off: the direct path.
        let off = ExecutorConfig {
            enabled: Some(false),
            ..Default::default()
        };
        assert!(prepare(&off, directory.path(), true).unwrap().is_none());
        if xshell_platform::effective_uid() == 0 {
            // As root: the direct path, whatever the configuration says.
            let on = ExecutorConfig::default();
            assert!(prepare(&on, directory.path(), true).unwrap().is_none());
            return;
        }
        // A program that cannot be run again as an executor, and names no
        // other: the direct path.
        let embedded = ExecutorConfig::default();
        assert!(
            prepare(&embedded, directory.path(), false)
                .unwrap()
                .is_none()
        );
        // A named program that is missing is an error, not a fallback.
        let missing = ExecutorConfig {
            program: Some(directory.path().join("absent")),
            ..Default::default()
        };
        let error = prepare(&missing, directory.path(), true).unwrap_err();
        assert!(format!("{error:#}").contains("does not exist"));
    }
}
