//! The executor: runs what the session host approved, as the person.

use crate::protocol::{ExitReport, Frame, MAX_VARIABLES, PROTOCOL_VERSION, Request};
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// The most commands one executor runs at once, unless configured.
pub const DEFAULT_MAX_COMMANDS: usize = 32;

/// How long a connection has to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct ServeConfig {
    /// Where to listen.
    pub socket: PathBuf,
    /// The account the session host runs under: the only one served.
    pub service_uid: u32,
    /// The most commands to run at once; further requests are refused.
    pub max_commands: usize,
    /// Exit, ending every running command, once this process is no longer
    /// the executor's parent. A session host that starts its own executor
    /// passes its pid, so the executor does not outlive it.
    pub exit_with_parent: Option<u32>,
}

/// Set by [`stop_on_termination`]'s handler.
static TERMINATED: AtomicBool = AtomicBool::new(false);

/// End every running command and exit when this process is asked to stop
/// (SIGTERM or SIGINT), rather than leaving the commands running with
/// nothing supervising them. For the executor binary; call it once, before
/// [`Server::run`].
pub fn stop_on_termination() {
    extern "C" fn terminated(_signal: libc::c_int) {
        TERMINATED.store(true, Ordering::SeqCst);
    }
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only stores to an atomic, which is
        // async-signal-safe, and has the signature signal(2) expects.
        unsafe {
            libc::signal(
                signal,
                terminated as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
    }
}

/// The process groups of the commands running now.
type Running = Arc<Mutex<Vec<Weak<Group>>>>;

fn parent_pid() -> u32 {
    // SAFETY: getppid(2) takes no arguments and cannot fail.
    unsafe { libc::getppid() as u32 }
}

/// Watch for a reason to stop: a termination signal, or the parent this
/// executor was started for having gone. Then end every running command
/// and exit.
fn watch_for_stop(running: Running, parent: Option<u32>) {
    let spawned = std::thread::Builder::new()
        .name("executor-stop".into())
        .spawn(move || {
            loop {
                let orphaned = parent.is_some_and(|parent| parent_pid() != parent);
                if orphaned || TERMINATED.load(Ordering::SeqCst) {
                    let running = running
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    for group in running.iter().filter_map(Weak::upgrade) {
                        group.kill();
                    }
                    std::process::exit(0);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
    if let Err(error) = spawned {
        eprintln!("xshell-executor: cannot watch for a stop: {error}");
    }
}

/// A bound executor.
#[derive(Debug)]
pub struct Server {
    listener: UnixListener,
    config: ServeConfig,
}

impl Server {
    /// Bind the executor's socket. Refuses to run as root: an executor has
    /// exactly the authority of the person it runs as, and root's is not
    /// one to lend out.
    pub fn bind(config: ServeConfig) -> Result<Self> {
        if xshell_platform::effective_uid() == 0 {
            bail!("refusing to run an executor as root");
        }
        if config.max_commands == 0 {
            bail!("max commands must be at least 1");
        }
        clear_stale_socket(&config.socket)?;
        let listener = UnixListener::bind(&config.socket)
            .with_context(|| format!("cannot listen on {}", config.socket.display()))?;
        // Anyone may connect: a person cannot grant one other account
        // access to a socket without sharing a group with it. Who is served
        // is decided by the peer check, before a request is read.
        std::fs::set_permissions(&config.socket, std::fs::Permissions::from_mode(0o666))
            .with_context(|| format!("cannot set the mode of {}", config.socket.display()))?;
        Ok(Self { listener, config })
    }

    pub fn socket(&self) -> &Path {
        &self.config.socket
    }

    /// Serve connections until the listener fails.
    pub fn run(self) -> Result<()> {
        let active = Arc::new(AtomicUsize::new(0));
        let running: Running = Arc::default();
        watch_for_stop(Arc::clone(&running), self.config.exit_with_parent);
        for stream in self.listener.incoming() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("cannot accept a connection"),
            };
            let config = self.config.clone();
            let active = Arc::clone(&active);
            let running = Arc::clone(&running);
            let spawned = std::thread::Builder::new()
                .name("executor-command".into())
                .spawn(move || {
                    if let Err(error) = serve_connection(stream, &config, &active, &running) {
                        eprintln!("xshell-executor: {error:#}");
                    }
                });
            if let Err(error) = spawned {
                eprintln!("xshell-executor: cannot start a thread: {error}");
            }
        }
        Ok(())
    }
}

/// Remove a socket this account left behind and nothing serves. A socket
/// that answers, or that is not this account's, is left alone.
fn clear_stale_socket(socket: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(socket) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect {}", socket.display()));
        }
    };
    if !metadata.file_type().is_socket() {
        bail!("{} exists and is not a socket", socket.display());
    }
    if metadata.uid() != xshell_platform::effective_uid() {
        bail!(
            "{} belongs to uid {}, not to this account",
            socket.display(),
            metadata.uid()
        );
    }
    if UnixStream::connect(socket).is_ok() {
        bail!("an executor is already serving {}", socket.display());
    }
    std::fs::remove_file(socket).with_context(|| format!("cannot remove {}", socket.display()))
}

/// Counts a running command against the limit for as long as it lives.
struct Slot<'a>(&'a AtomicUsize);

impl<'a> Slot<'a> {
    fn take(active: &'a AtomicUsize, limit: usize) -> Option<Self> {
        active
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count < limit).then_some(count + 1)
            })
            .ok()
            .map(|_| Self(active))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn serve_connection(
    stream: UnixStream,
    config: &ServeConfig,
    active: &AtomicUsize,
    running: &Running,
) -> Result<()> {
    // Who is asking comes from the kernel. Nothing is read from, or said
    // to, any account but the session host's.
    let peer = xshell_platform::peer_uid(&stream).context("cannot identify the peer")?;
    if peer != config.service_uid {
        bail!(
            "connection from uid {peer} closed: this executor serves only uid {}",
            config.service_uid
        );
    }
    match stream.set_read_timeout(Some(REQUEST_TIMEOUT)) {
        // macOS refuses this on a socket whose peer has hung up, as a
        // session host does that only asks whether an executor answers.
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => return Ok(()),
        result => result?,
    }
    let request = match Frame::read(&stream) {
        Ok(Some(Frame::Request(request))) => request,
        Ok(Some(Frame::Open(request))) => {
            let Some(_slot) = Slot::take(active, config.max_commands) else {
                return refuse(&stream, "this executor is doing as much as it may");
            };
            return open_object(&stream, &request);
        }
        Ok(Some(Frame::PrepareWrite(request))) => {
            let Some(_slot) = Slot::take(active, config.max_commands) else {
                return refuse(&stream, "this executor is doing as much as it may");
            };
            // A prepared write waits for a person's decision for as long as
            // that takes.
            stream.set_read_timeout(None)?;
            return write_file(&stream, &request);
        }
        Ok(Some(_)) => return refuse(&stream, "the first frame must be a request"),
        Ok(None) => return Ok(()),
        Err(error) => return refuse(&stream, &format!("{error:#}")),
    };
    stream.set_read_timeout(None)?;
    if let Err(error) = check(&request) {
        return refuse(&stream, &format!("{error:#}"));
    }
    let Some(_slot) = Slot::take(active, config.max_commands) else {
        return refuse(
            &stream,
            "this executor is running as many commands as it may",
        );
    };
    let shell = request
        .shell
        .clone()
        .or_else(|| std::env::var_os("SHELL").map(PathBuf::from))
        .filter(|shell| shell.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
    let mut command = Command::new(&shell);
    command
        .arg("-c")
        .arg(&request.command)
        .current_dir(&request.cwd)
        // As for a command the session host starts itself: only the agent
        // allowlist, here drawn from the person's environment, so a token
        // the executor was started with is not handed to every command.
        .env_clear()
        .envs(
            std::env::vars_os()
                .filter(|(name, _)| xshell_platform::environment::is_agent_variable(name)),
        )
        .envs(request.env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so the command and everything it starts
        // can be ended together.
        .process_group(0);
    xshell_platform::descriptors::restrict_inherited_descriptors(&mut command);
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return refuse(
                &stream,
                &format!(
                    "cannot run {} in {}: {error}",
                    shell.display(),
                    request.cwd.display()
                ),
            );
        }
    };
    supervise(stream, child, running)
}

/// Open the object a read-only tool asked for, as this account, by the
/// same confined walk the session host uses for itself, and hand over the
/// open descriptor with the path the walk took. Nothing is read here and
/// no rule about what may be read is applied here: the session host decides
/// that, from what is reported, before it reads from the descriptor.
fn open_object(stream: &UnixStream, request: &crate::OpenRequest) -> Result<()> {
    use std::os::fd::AsFd;
    if request.version != PROTOCOL_VERSION {
        return refuse(
            stream,
            &format!(
                "request speaks executor protocol {}, this executor speaks {PROTOCOL_VERSION}",
                request.version
            ),
        );
    }
    if !request.root.is_absolute() {
        return refuse(stream, "the root must be an absolute path");
    }
    let opened = match xshell_execution::open_confined(&request.root, &request.path, request.kind) {
        Ok(opened) => opened,
        // The message is the tool's own error, and is shown as it is.
        Err(error) => return refuse(stream, &format!("{error:#}")),
    };
    let frame = Frame::Opened(crate::OpenedReport {
        path: opened.path,
        identities: opened.identities,
    })
    .encode()?;
    xshell_platform::passing::send_with_descriptor(stream, &frame, opened.descriptor.as_fd())
        .context("cannot hand over the descriptor")?;
    Ok(())
}

/// The most bytes of content a write may be sent: the session host's own
/// limit, with room for a chunk more so that it is the one to say so.
const MAX_WRITE_BYTES: usize = xshell_execution::MAX_EDIT_BYTES + crate::protocol::MAX_FRAME_BYTES;

/// Resolve where a write would land, report it, and hold it until this
/// connection says to write or closes. The write is carried out here, as
/// this account, by the same code the session host uses for itself, so the
/// file is the person's and what is written is what was resolved. No rule
/// about what may be written is applied here: the session host decides
/// that, from the report, before it says to write.
fn write_file(stream: &UnixStream, request: &crate::WriteRequest) -> Result<()> {
    if request.version != PROTOCOL_VERSION {
        return refuse(
            stream,
            &format!(
                "request speaks executor protocol {}, this executor speaks {PROTOCOL_VERSION}",
                request.version
            ),
        );
    }
    if !request.root.is_absolute() {
        return refuse(stream, "the root must be an absolute path");
    }
    let mut session = match xshell_execution::prepare_write_session(
        &request.root,
        &request.path,
        request.must_exist,
    ) {
        Ok(session) => session,
        // The message is the tool's own error, and is shown as it is.
        Err(error) => return refuse(stream, &format!("{error:#}")),
    };
    Frame::WritePrepared(session.report().clone()).write(stream)?;

    let mut content = Vec::new();
    loop {
        match Frame::read(stream)? {
            Some(Frame::Input(bytes)) => {
                if content.len() + bytes.len() > MAX_WRITE_BYTES {
                    return refuse(stream, "the content is larger than a write may be");
                }
                content.extend_from_slice(&bytes);
            }
            Some(Frame::WriteAll) => {
                return match session.write(&content) {
                    Ok(created) => Frame::Written { created }.write(stream),
                    Err(error) => refuse(stream, &format!("{error:#}")),
                };
            }
            Some(Frame::ReadExisting) => match session.read_existing() {
                Ok(text) => {
                    for chunk in text.as_bytes().chunks(64 * 1024) {
                        Frame::Output(chunk.to_vec()).write(stream)?;
                    }
                    Frame::ExistingEnd.write(stream)?;
                    content.clear();
                }
                Err(error) => return refuse(stream, &format!("{error:#}")),
            },
            Some(Frame::ReplaceAll) => {
                let Ok(text) = std::str::from_utf8(&content) else {
                    return refuse(stream, "the replacement is not UTF-8 text");
                };
                return match session.replace_existing(text) {
                    Ok(()) => Frame::Written { created: false }.write(stream),
                    Err(error) => refuse(stream, &format!("{error:#}")),
                };
            }
            // The session host decided against the write, or went away:
            // nothing was changed.
            None => return Ok(()),
            Some(_) => return refuse(stream, "unexpected frame while a write is held"),
        }
    }
}

fn refuse(stream: &UnixStream, message: &str) -> Result<()> {
    Frame::Refused(message.to_owned()).write(stream)?;
    Ok(())
}

/// What an executor runs whoever asks: a request this build understands,
/// with absolute paths and only the variables a request may set.
fn check(request: &Request) -> Result<()> {
    if request.version != PROTOCOL_VERSION {
        bail!(
            "request speaks executor protocol {}, this executor speaks {PROTOCOL_VERSION}",
            request.version
        );
    }
    if request
        .shell
        .as_ref()
        .is_some_and(|shell| !shell.is_absolute())
    {
        bail!("the shell must be an absolute path");
    }
    if !request.cwd.is_absolute() {
        bail!("the working directory must be an absolute path");
    }
    if request.command.contains('\0') {
        bail!("the command contains a NUL byte");
    }
    if request.env.len() > MAX_VARIABLES {
        bail!("a request may set at most {MAX_VARIABLES} variables");
    }
    for (name, value) in &request.env {
        if !crate::permitted_variable(name) {
            bail!("a request may not set the variable {name:?}");
        }
        if value.contains('\0') {
            bail!("the value of {name:?} contains a NUL byte");
        }
    }
    Ok(())
}

/// Where a command's process group is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The command has not been reaped. Its pid, which is the group's id,
    /// cannot be given to anything else, so the group is safe to signal.
    Running,
    /// The command has been reaped and may have left processes in the
    /// group. The id stays theirs while any of them lives.
    Lingering,
    /// Nothing is left, or nothing more is to be signalled.
    Ended,
}

/// A command's process group.
struct Group {
    pid: u32,
    phase: Mutex<Phase>,
}

impl Group {
    fn signal(&self, signal: libc::c_int) -> bool {
        // SAFETY: kill(2) with a negative pid signals a process group and
        // takes no pointers. Signal 0 only checks that it has members.
        unsafe { libc::kill(-(self.pid as libc::pid_t), signal) == 0 }
    }

    fn phase(&self) -> std::sync::MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// End every process in the group.
    fn kill(&self) {
        let mut phase = self.phase();
        match *phase {
            Phase::Running => {
                self.signal(libc::SIGKILL);
            }
            // Only while the group still has members: once it is empty its
            // id can be given to something else.
            Phase::Lingering => {
                if self.signal(0) {
                    self.signal(libc::SIGKILL);
                }
                *phase = Phase::Ended;
            }
            Phase::Ended => {}
        }
    }

    /// Whether processes the reaped command left behind still run.
    fn lingers(&self) -> bool {
        let mut phase = self.phase();
        if *phase == Phase::Lingering && !self.signal(0) {
            *phase = Phase::Ended;
        }
        *phase == Phase::Lingering
    }
}

/// How long output is waited for once a command and everything it started
/// have gone: what they wrote is already in the pipes.
const DRAIN: Duration = Duration::from_secs(2);

/// How often a lingering group is checked.
const LINGER_POLL: Duration = Duration::from_millis(50);

/// Relay the command's streams and report its exit. Processes it leaves
/// running keep the connection open: their output still follows, the relay
/// is told when nothing holds the output any longer, and the connection
/// closes when the last of them exits. The connection closing from the
/// other side, at any point, ends the whole group.
fn supervise(stream: UnixStream, mut child: Child, running: &Running) -> Result<()> {
    let group = Arc::new(Group {
        pid: child.id(),
        phase: Mutex::new(Phase::Running),
    });
    {
        let mut running = running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        running.retain(|group| group.strong_count() > 0);
        running.push(Arc::downgrade(&group));
    }
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    send(&writer, &Frame::Started { pid: child.id() });

    let stdout = child.stdout.take().context("the command has no stdout")?;
    let stderr = child.stderr.take().context("the command has no stderr")?;
    let stdin = child.stdin.take();
    let output = pump(stdout, Arc::clone(&writer), Frame::Output);
    let errors = pump(stderr, Arc::clone(&writer), Frame::Error);

    // Input from the relay. The connection closing, for any reason, is the
    // session host abandoning the command: its whole group ends.
    let input = {
        let reader = stream.try_clone()?;
        let group = Arc::clone(&group);
        std::thread::spawn(move || {
            let mut stdin = stdin;
            loop {
                match Frame::read(&reader) {
                    Ok(Some(Frame::Input(bytes))) => {
                        if let Some(pipe) = stdin.as_mut()
                            && pipe.write_all(&bytes).is_err()
                        {
                            stdin = None;
                        }
                    }
                    Ok(Some(Frame::InputEnd)) => stdin = None,
                    Ok(Some(_)) | Ok(None) | Err(_) => {
                        group.kill();
                        return;
                    }
                }
            }
        })
    };

    // Wait without reaping, so the group id stays the command's until the
    // phase changes under the lock: a kill from the input thread or the
    // stop watcher never signals an id that has been given away.
    if !wait_without_reaping(child.id()) {
        eprintln!("xshell-executor: cannot wait for the command without reaping it");
    }
    let status = {
        let mut phase = group.phase();
        let status = child.wait();
        if *phase == Phase::Running {
            *phase = Phase::Lingering;
        }
        status
    };
    let lingering = group.lingers();
    let report = match status {
        Ok(status) => ExitReport {
            code: status.code(),
            signal: status.signal(),
            lingering,
        },
        Err(_) => ExitReport {
            code: None,
            signal: None,
            lingering,
        },
    };
    if !lingering {
        // Nothing is left to write; what was written is read to its end.
        join_within(&output, DRAIN);
        join_within(&errors, DRAIN);
        send(&writer, &Frame::Exit(report));
    } else {
        send(&writer, &Frame::Exit(report));
        let mut told = false;
        while group.lingers() {
            if !told && output.is_finished() && errors.is_finished() {
                told = send(&writer, &Frame::OutputEnd);
            }
            std::thread::sleep(LINGER_POLL);
        }
        join_within(&output, DRAIN);
        join_within(&errors, DRAIN);
    }
    *group.phase() = Phase::Ended;
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = input.join();
    Ok(())
}

/// Wait up to `limit` for a stream's pump to reach the end of its stream.
fn join_within(pump: &std::thread::JoinHandle<()>, limit: Duration) {
    let deadline = std::time::Instant::now() + limit;
    while !pump.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Block until the process `pid` has exited, leaving it for `wait` to reap.
/// False when the platform would not wait that way.
fn wait_without_reaping(pid: u32) -> bool {
    loop {
        // SAFETY: `siginfo_t` is plain data that waitid(2) fills in.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid(2) writes only to `info`, which outlives the call.
        // WNOWAIT leaves the child waitable, so its pid stays reserved.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return true;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

fn send(writer: &Mutex<UnixStream>, frame: &Frame) -> bool {
    let stream = writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    frame.write(&*stream).is_ok()
}

/// Copy `source` to the relay as frames until it ends or the relay is gone.
fn pump(
    mut source: impl Read + Send + 'static,
    writer: Arc<Mutex<UnixStream>>,
    frame: fn(Vec<u8>) -> Frame,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            match source.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    if !send(&writer, &frame(buffer[..read].to_vec())) {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request {
            version: PROTOCOL_VERSION,
            shell: Some("/bin/sh".into()),
            command: "true".into(),
            cwd: "/".into(),
            env: Vec::new(),
            call_id: None,
        }
    }

    /// The session host connects and hangs up to learn whether an executor
    /// answers. macOS refuses to set a timeout on a socket whose peer has
    /// gone, which was reported as an error at every start.
    #[test]
    fn a_peer_that_only_asks_whether_anyone_answers_is_not_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("x.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        drop(UnixStream::connect(&socket).unwrap());
        let (stream, _) = listener.accept().unwrap();
        let config = ServeConfig {
            socket,
            service_uid: xshell_platform::effective_uid(),
            max_commands: 1,
            exit_with_parent: None,
        };
        serve_connection(stream, &config, &AtomicUsize::new(0), &Running::default()).unwrap();
    }

    #[test]
    fn requests_are_checked_before_anything_runs() {
        assert!(check(&request()).is_ok());
        let mut other_version = request();
        other_version.version = PROTOCOL_VERSION + 1;
        assert!(check(&other_version).is_err());
        let mut relative_shell = request();
        relative_shell.shell = Some("sh".into());
        assert!(check(&relative_shell).is_err());
        let mut relative_cwd = request();
        relative_cwd.cwd = "work".into();
        assert!(check(&relative_cwd).is_err());
        let mut preload = request();
        preload.env = vec![("LD_PRELOAD".into(), "/tmp/x.so".into())];
        assert!(check(&preload).is_err());
        let mut many = request();
        many.env = (0..=MAX_VARIABLES)
            .map(|index| (format!("XSHELL_{index}"), String::new()))
            .collect();
        assert!(check(&many).is_err());
    }

    #[test]
    fn the_command_limit_is_released_when_a_command_ends() {
        let active = AtomicUsize::new(0);
        let first = Slot::take(&active, 1).expect("first");
        assert!(Slot::take(&active, 1).is_none());
        drop(first);
        assert!(Slot::take(&active, 1).is_some());
    }
}
