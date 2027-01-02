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
    /// Where the executors of other accounts are found: the executor of
    /// the account with uid `U` listens at `<rendezvous>/U/executor.sock`,
    /// in a directory only that account can write. Needed only by a daemon
    /// that serves accounts other than its own (`client_uids`).
    pub rendezvous: Option<PathBuf>,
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

    fn prepare_write(
        &self,
        root: &Path,
        requested: &str,
        must_exist: bool,
    ) -> Result<Box<dyn xshell_execution::WriteSession>> {
        xshell_executor::prepare_write(
            &self.socket,
            self.owner_uid,
            &xshell_executor::WriteRequest {
                version: xshell_executor::PROTOCOL_VERSION,
                root: root.to_owned(),
                path: requested.to_owned(),
                must_exist,
            },
        )
    }
}

/// How to start this daemon's own executor.
#[derive(Debug, Clone)]
struct Launch {
    program: Vec<OsString>,
    socket: PathBuf,
    uid: u32,
    /// Where the pid of the executor this daemon started is recorded, for
    /// the daemon that follows it (see [`retire_leftover`]).
    pid_file: PathBuf,
}

impl Launch {
    /// Start the executor and wait for it to answer.
    fn start(&self) -> Result<std::process::Child> {
        let mut serve = std::process::Command::new(&self.program[0]);
        serve
            .args(&self.program[1..])
            .arg("serve")
            .arg("--socket")
            .arg(&self.socket)
            .arg("--service-uid")
            .arg(self.uid.to_string())
            .arg("--exit-with-parent")
            .arg(std::process::id().to_string())
            .stdin(Stdio::null());
        // The daemon waits for this child itself, so its orphan reaper
        // leaves it alone.
        let mut child =
            xshell_platform::children::spawn_waited(|| serve.spawn(), |child| Some(child.id()))
                .with_context(|| {
                    format!("cannot start {}", Path::new(&self.program[0]).display())
                })?;
        let deadline = Instant::now() + START_TIMEOUT;
        while !answers(&self.socket, self.uid) {
            if let Some(status) = child.try_wait()? {
                bail!("the executor exited as it started ({status})");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "the executor did not answer at {} within {} seconds",
                    self.socket.display(),
                    START_TIMEOUT.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // Not fatal: without the record, the next daemon falls back to
        // waiting out an executor this one leaves behind.
        if let Err(error) = std::fs::write(&self.pid_file, child.id().to_string()) {
            eprintln!(
                "xshelld warning: cannot record the executor's pid in {}: {error}",
                self.pid_file.display()
            );
        }
        Ok(child)
    }
}

/// The file, in the state directory, that names the executor its daemon
/// started.
const PID_FILE: &str = "executor.pid";

/// How long an executor an earlier daemon left behind is given to go.
const RETIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// The pid of the executor answering at `socket` for `uid`, if one does.
fn answering_pid(socket: &Path, uid: u32) -> Option<u32> {
    let stream = UnixStream::connect(socket).ok()?;
    (xshell_platform::peer_uid(&stream).ok()? == uid)
        .then(|| xshell_platform::peer_pid(&stream).ok())
        .flatten()
}

/// End the executor an earlier daemon in this state directory started, if
/// it is still answering.
///
/// A daemon that is killed cannot end its executor, which notices a moment
/// later and exits. Until then it answers, and a daemon started in that
/// moment would take it for an executor someone runs for it, use it, and
/// be left with none and nothing to start another. So it is told to go,
/// and this daemon starts its own. Only the process the earlier daemon
/// recorded is touched, and only while it is the one answering: an
/// executor a person runs themselves is left alone.
fn retire_leftover(socket: &Path, uid: u32, pid_file: &Path) {
    let Some(recorded) = std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
    else {
        return;
    };
    let _ = std::fs::remove_file(pid_file);
    let deadline = Instant::now() + RETIRE_TIMEOUT;
    let mut told = false;
    while answering_pid(socket, uid) == Some(recorded) {
        if !told {
            // SAFETY: kill(2) with a pid and a signal number; the pid is
            // the process answering at this account's own executor socket.
            unsafe { libc::kill(recorded as libc::pid_t, libc::SIGTERM) };
            told = true;
        }
        if Instant::now() >= deadline {
            eprintln!(
                "xshelld warning: the executor an earlier xshelld started (pid {recorded}) is                  still answering at {}",
                socket.display()
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How often a daemon checks that the executor it started is still there.
const WATCH_INTERVAL: Duration = Duration::from_millis(200);

/// An executor that ends this soon after it started did not get going.
const SETTLED: Duration = Duration::from_secs(10);

/// How many times in a row an executor may fail to get going before the
/// daemon stops starting it again.
const MAX_FAILED_STARTS: u32 = 5;

#[derive(Debug)]
struct Watched {
    /// The running executor. `None` once the daemon has given up on it.
    child: Option<std::process::Child>,
    started: Instant,
    failed_starts: u32,
    stopping: bool,
}

/// An executor the daemon started. It is started again if it ends while
/// the daemon runs, and ended when this is dropped.
#[derive(Debug)]
pub struct ManagedExecutor {
    watched: Arc<std::sync::Mutex<Watched>>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

impl ManagedExecutor {
    /// Take charge of `child`, which `launch` started.
    fn watch(child: std::process::Child, launch: Launch) -> Self {
        let watched = Arc::new(std::sync::Mutex::new(Watched {
            child: Some(child),
            started: Instant::now(),
            failed_starts: 0,
            stopping: false,
        }));
        let watcher = {
            let watched = Arc::clone(&watched);
            std::thread::Builder::new()
                .name("xshelld-executor".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(WATCH_INTERVAL);
                        let mut watched = watched
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if watched.stopping {
                            return;
                        }
                        let Some(child) = watched.child.as_mut() else {
                            return;
                        };
                        let status = match child.try_wait() {
                            Ok(Some(status)) => status,
                            Ok(None) => continue,
                            Err(error) => {
                                eprintln!("xshelld: cannot watch the executor: {error}");
                                return;
                            }
                        };
                        // Without an executor no command runs and no file
                        // is read, so one that ends is started again.
                        watched.failed_starts = if watched.started.elapsed() < SETTLED {
                            watched.failed_starts + 1
                        } else {
                            0
                        };
                        if watched.failed_starts >= MAX_FAILED_STARTS {
                            eprintln!(
                                "xshelld: the executor ended ({status}) {MAX_FAILED_STARTS} \
                                 times without getting going; it is not started again, and \
                                 agent commands and file reads will fail until xshelld is \
                                 restarted"
                            );
                            watched.child = None;
                            return;
                        }
                        eprintln!("xshelld: the executor ended ({status}); starting it again");
                        match launch.start() {
                            Ok(child) => {
                                watched.child = Some(child);
                                watched.started = Instant::now();
                            }
                            Err(error) => {
                                eprintln!(
                                    "xshelld: the executor could not be started again: \
                                     {error:#}; agent commands and file reads will fail until \
                                     xshelld is restarted"
                                );
                                watched.child = None;
                                return;
                            }
                        }
                    }
                })
                .ok()
        };
        Self { watched, watcher }
    }
}

impl Drop for ManagedExecutor {
    fn drop(&mut self) {
        {
            let mut watched = self
                .watched
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            watched.stopping = true;
            if let Some(mut child) = watched.child.take() {
                // Asked to stop, an executor ends its commands and exits.
                // It would do the same on noticing the daemon gone.
                // SAFETY: kill(2) takes no pointers; the pid is this
                // daemon's own child, which it has not yet waited for.
                unsafe {
                    libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
                }
                let _ = child.wait();
            }
        }
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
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

/// Whose executor does what, for a daemon that serves several accounts.
///
/// A session's commands and files go to its owner's executor and to no
/// other: the daemon's own for its own account, and for any other account
/// the one that account runs at its place in the rendezvous directory,
/// which must answer as that account. Where there is none to go to, the
/// work is refused. Nothing is ever done for one account by another's
/// executor, or by the daemon itself.
#[derive(Debug, Clone)]
pub struct Executors {
    own_uid: u32,
    runner: Arc<dyn ShellRunner>,
    files: Arc<dyn xshell_execution::FileOpener>,
    /// The relay's command line and the rendezvous directory, when other
    /// accounts' executors can be reached at all.
    others: Option<(Vec<OsString>, PathBuf)>,
    /// Tests: act for every account as for this one, so that a test in one
    /// account can stand for several.
    everyone: bool,
}

impl Executors {
    /// Tests: one that acts for every account itself, directly.
    #[cfg(test)]
    pub(crate) fn direct_for_everyone() -> Self {
        Self {
            everyone: true,
            ..Self::own(
                Arc::new(xshell_execution::AmbientRunner),
                Arc::new(xshell_execution::DirectOpener),
            )
        }
    }

    /// A daemon that does everything for its own account itself, or
    /// through `runner` and `files`, and nothing for any other.
    pub fn own(runner: Arc<dyn ShellRunner>, files: Arc<dyn xshell_execution::FileOpener>) -> Self {
        Self {
            own_uid: xshell_platform::effective_uid(),
            runner,
            files,
            others: None,
            everyone: false,
        }
    }

    /// The account this daemon runs as.
    pub fn own_uid(&self) -> u32 {
        self.own_uid
    }

    /// The executor socket of the account `uid`, if other accounts'
    /// executors can be reached.
    fn socket_of(&self, uid: u32) -> Option<(&[OsString], PathBuf)> {
        let (program, rendezvous) = self.others.as_ref()?;
        Some((
            program,
            rendezvous.join(uid.to_string()).join("executor.sock"),
        ))
    }

    /// Who opens and writes the files of `owner`'s sessions.
    pub fn files_for(&self, owner: u32) -> Arc<dyn xshell_execution::FileOpener> {
        if owner == self.own_uid || self.everyone {
            return Arc::clone(&self.files);
        }
        match self.socket_of(owner) {
            Some((_, socket)) => Arc::new(ExecutorFiles {
                socket,
                owner_uid: owner,
            }),
            None => Arc::new(NoExecutor { owner }),
        }
    }

    /// How the shell commands of `owner`'s sessions are started.
    pub fn runner_for(&self, owner: u32) -> Arc<dyn ShellRunner> {
        if owner == self.own_uid || self.everyone {
            return Arc::clone(&self.runner);
        }
        match self.socket_of(owner) {
            Some((program, socket)) => Arc::new(ExecutorRunner {
                program: program.to_vec(),
                socket,
                owner_uid: owner,
            }),
            None => Arc::new(NoExecutor { owner }),
        }
    }
}

/// Stands where the executor of an account would be when this daemon has
/// no way to reach one: everything is refused, saying why.
#[derive(Debug, Clone, Copy)]
struct NoExecutor {
    owner: u32,
}

impl NoExecutor {
    fn refusal(&self) -> anyhow::Error {
        anyhow::anyhow!(
            "this session host cannot act for account {}: it acts for another account only \
             through that account's executor, and none is configured \
             (session_fabric.executor.rendezvous)",
            self.owner
        )
    }
}

impl ShellRunner for NoExecutor {
    fn assurance(&self) -> ShellAssurance {
        ShellAssurance::Ambient
    }

    fn command(
        &self,
        _shell: &Path,
        _command: &str,
        _cwd: &Path,
    ) -> Result<tokio::process::Command> {
        Err(self.refusal())
    }
}

impl xshell_execution::FileOpener for NoExecutor {
    fn open(
        &self,
        _root: &Path,
        _requested: &str,
        _kind: xshell_execution::ObjectKind,
    ) -> Result<xshell_execution::Opened> {
        Err(self.refusal())
    }

    fn prepare_write(
        &self,
        _root: &Path,
        _requested: &str,
        _must_exist: bool,
    ) -> Result<Box<dyn xshell_execution::WriteSession>> {
        Err(self.refusal())
    }
}

/// What a daemon with executors on uses.
#[derive(Debug)]
pub struct Prepared {
    /// Whose executor does what: this account's, and other accounts'.
    pub executors: Executors,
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
    // Other accounts' executors are reached only where the configuration
    // says they are.
    let others = config
        .rendezvous
        .clone()
        .map(|rendezvous| (program.clone(), rendezvous));
    let executors = |runner: &Arc<dyn ShellRunner>,
                     files: &Arc<dyn xshell_execution::FileOpener>| Executors {
        own_uid: own,
        runner: Arc::clone(runner),
        files: Arc::clone(files),
        others: others.clone(),
        everyone: false,
    };
    let pid_file = state_directory.join(PID_FILE);
    retire_leftover(&socket, own, &pid_file);
    // An executor this account already runs is used as it is.
    if answers(&socket, own) {
        return Ok(Some(Prepared {
            executors: executors(&runner, &files),
            managed: None,
        }));
    }
    let launch = Launch {
        program,
        socket,
        uid: own,
        pid_file,
    };
    let child = launch.start()?;
    Ok(Some(Prepared {
        executors: executors(&runner, &files),
        managed: Some(ManagedExecutor::watch(child, launch)),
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
