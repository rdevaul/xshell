//! The session daemon, `xshelld`, as a library.
//!
//! The `xshelld` binary is [`Daemon::new().main()`](Daemon::main). A program
//! that compiles in its own tool providers builds the same daemon with
//! [`Daemon::with_tools`] and gets every `xshelld` command (serving, `probe`,
//! `serve-stdio`, `serve-pty-stdio`, `service`) unchanged; see
//! `docs/tool-providers.md`.

use crate::{
    ClientPtyFrame, ClientRequest, ConfiguredModel, ContextSource, CredentialRoutes,
    DAEMON_PROBE_SCHEMA_VERSION, DaemonAudit, DaemonPolicy, DaemonProbeReport, DaemonProbeStatus,
    ExecutionCoordinator, PersistenceMode, PtyAudit, PtyClaim, PtyCoordinator,
    SESSION_PROTOCOL_VERSION, ServerPtyFrame, ServerResponse, SessionActivity, SessionConfig,
    SessionHandshake, SessionRegistry, complete_shell, read_client_frame, tokens_match,
    write_server_frame,
};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::Deserialize;
use std::ffi::CStr;
use std::fs;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_execution::{ContextProvider, ToolRegistry};
use xshell_platform::LockExt;
use xshell_platform::service::{ServiceDefinition, ServiceManager, ServiceState, ServiceVerb};

const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;
/// Connections served at once. Each has a thread, so this also bounds the
/// threads clients can make the daemon start.
const MAX_CONNECTIONS: usize = 256;
/// How many of those connections may come from processes the daemon itself
/// started. Such a process is refused once it opens (F27), so it needs few;
/// the limit keeps an agent's commands from taking every place.
const MAX_DESCENDANT_CONNECTIONS: usize = 32;
/// The longest PTY stream ticket.
const MAX_TICKET_BYTES: usize = 128;
/// How long a new connection has to send its open request.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client has to finish a request once it has sent the first byte.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(1);
const VIEW_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounded wait for a service manager to finish starting or stopping a unit.
const SERVICE_SETTLE_ATTEMPTS: usize = 20;
const SERVICE_SETTLE_INTERVAL: Duration = Duration::from_millis(100);
/// Bounded wait for a started daemon to begin accepting connections.
const DAEMON_READY_ATTEMPTS: usize = 30;
/// Bounded wait for a daemon running outside the service to finish its work.
const OUTSIDE_DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Local session execution and persistence service for xshell"
)]
struct Args {
    #[command(subcommand)]
    command: Option<DaemonCommand>,

    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Ignore XSHELL_CONFIG and ~/.config/xshell/config.toml; use only
    /// command-line flags and built-in defaults. Intended for tests and
    /// hermetic deployments.
    #[arg(long, global = true, conflicts_with = "config")]
    no_user_config: bool,

    #[arg(long, global = true)]
    state_directory: Option<PathBuf>,

    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    #[arg(long, global = true)]
    host_alias: Option<String>,

    #[arg(long, global = true)]
    user: Option<String>,
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Report binary and running-daemon compatibility as one JSON object.
    Probe,
    /// Proxy the session protocol between stdin/stdout and the local daemon.
    ServeStdio,
    /// Claim a PTY ticket and proxy its framed binary stream over stdin/stdout.
    ServePtyStdio,
    /// Manage this user's xshelld service (launchd or systemd --user).
    #[command(subcommand)]
    Service(ServiceCommand),
    /// The executor built into this program: what `xshell-executor` does,
    /// so a session host can start its own without a second program
    /// (docs/fabric-executor-design.md).
    #[command(subcommand, hide = true)]
    Executor(xshell_executor::cli::Mode),
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    /// Write the per-user unit and start the daemon.
    Install,
    /// Stop the daemon and remove the per-user unit.
    Uninstall,
    /// Start an installed service.
    Start,
    /// Stop a running service without removing its unit.
    Stop,
    /// Restart the daemon, draining its work before the replacement starts.
    Restart,
    /// Report the installed service's state.
    Status,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    session_fabric: SessionConfig,
    #[serde(default)]
    audit: xshell_audit::AuditConfig,
    /// The model profiles, read only for the credential routes they declare.
    #[serde(default)]
    models: std::collections::BTreeMap<String, ConfiguredModel>,
}

/// The session daemon, configured by its command line and configuration file
/// and, for programs that embed it, by the tools they compile in.
#[derive(Debug, Clone)]
pub struct Daemon {
    tools: Arc<ToolRegistry>,
    context: Option<ContextSource>,
}

impl Default for Daemon {
    fn default() -> Self {
        Self::new()
    }
}

impl Daemon {
    /// The daemon `xshelld` runs: no provided tools.
    pub fn new() -> Self {
        Self {
            tools: ToolRegistry::empty(),
            context: None,
        }
    }

    /// Offer `tools` to every agent turn, in addition to the built-in tools.
    /// The registry is fixed for the daemon's lifetime.
    pub fn with_tools(mut self, tools: Arc<ToolRegistry>) -> Self {
        self.tools = tools;
        self
    }

    /// Ask `provider` for system-prompt text at the start of every agent
    /// turn. The text is sent with that turn's model requests, never stored
    /// in the session's history, and its hash is recorded in the audit log.
    pub fn with_context(mut self, provider: Arc<dyn ContextProvider>) -> Self {
        self.context = Some(ContextSource(provider));
        self
    }

    /// Parse the process's command line and run, exactly as `xshelld` does.
    /// `--help` and argument errors exit the process, as for any CLI.
    pub fn main(self) -> Result<()> {
        // This process's own command line is the daemon's, so running this
        // program again with `executor ...` reaches the built-in executor.
        run(Args::parse(), self.tools, self.context, true)
    }

    /// Run with an explicit command line (`args[0]` is the program name), for
    /// programs that build it themselves. `--help` and argument errors exit
    /// the process, as in [`main`](Self::main).
    pub fn run_with_args<I, T>(self, args: I) -> Result<()>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        // The program chose its own arguments, so it may not pass
        // `executor ...` through to here when run again.
        run(Args::parse_from(args), self.tools, self.context, false)
    }
}

fn run(
    mut args: Args,
    tools: Arc<ToolRegistry>,
    context: Option<ContextSource>,
    reenterable: bool,
) -> Result<()> {
    // The built-in executor reads no configuration and touches no state.
    if let Some(DaemonCommand::Executor(mode)) = args
        .command
        .take_if(|command| matches!(command, DaemonCommand::Executor(_)))
    {
        let own = std::env::current_exe()
            .map(|program| vec![program.into_os_string(), "executor".into()])
            .unwrap_or_default();
        std::process::exit(xshell_executor::cli::run(mode, own)?);
    }
    let config_path = if args.no_user_config {
        None
    } else {
        resolve_config_path(args.config)?
    };
    let ConfigFile {
        session_fabric: config,
        audit: audit_config,
        models,
    } = load_config(config_path.as_deref())?;
    let credential_routes = CredentialRoutes::from_profiles(&models)
        .context("invalid model profile in the session host's configuration")?;
    // Service management must stay usable on a host whose state directory does
    // not exist yet — installing the service is what creates it — so this runs
    // before the directory is required, with a best-effort socket path used
    // only to confirm the daemon came up.
    if let Some(DaemonCommand::Service(command)) = &args.command {
        let socket = args.socket.clone().or_else(|| config.resolved_socket());
        return run_service_command(command, config_path.as_deref(), socket.as_deref());
    }
    let state_directory = args
        .state_directory
        .or_else(|| config.resolved_state_directory())
        .context("session state directory is required")?;
    let socket = args
        .socket
        .or(config.socket.clone())
        .unwrap_or_else(|| state_directory.join("xshelld.sock"));
    if matches!(args.command, Some(DaemonCommand::Probe)) {
        return print_probe(&socket);
    }
    if matches!(args.command, Some(DaemonCommand::ServeStdio)) {
        return serve_stdio(&socket);
    }
    if matches!(args.command, Some(DaemonCommand::ServePtyStdio)) {
        return serve_pty_stdio(&socket);
    }
    let host_alias = validate_host_alias(
        args.host_alias
            .or_else(|| config.host_alias.clone())
            .unwrap_or_else(system_hostname),
    )?;
    let user = args.user.unwrap_or_else(system_user);
    let host_id = load_or_create_host_id(&state_directory)?;
    config.validate_budgets()?;
    config.shell.validate()?;
    let skills = crate::DaemonSkills::open(&config.skills, &state_directory)?;
    // One daemon per state directory: held until the process exits (F21).
    let _state_lock = lock_state_directory(&state_directory)?;
    let executor = crate::executor::prepare(&config.executor, &state_directory, reenterable)?;
    if let Some(executor) = &executor {
        println!(
            "executor: agent shell commands and file reads go through an executor ({})",
            if executor.managed.is_some() {
                "started by this daemon"
            } else {
                "already running"
            }
        );
    }
    let runner = executor
        .as_ref()
        .map(|executor| Arc::clone(&executor.runner));
    let files = executor
        .as_ref()
        .map(|executor| Arc::clone(&executor.files));
    let session_files: Arc<dyn xshell_execution::FileOpener> = files
        .clone()
        .unwrap_or_else(|| Arc::new(xshell_execution::DirectOpener));
    let mut registry = SessionRegistry::load_with(
        state_directory.clone(),
        host_id,
        host_alias,
        user,
        Arc::clone(&session_files),
    )?;
    registry.set_max_sessions(config.max_sessions);
    let registry = Arc::new(Mutex::new(registry));
    // `skill_read` is the daemon's own tool, offered only to sessions that
    // have skills (docs/signed-skills.md §6.3).
    let tools = match &skills {
        Some(skills) => tools
            .with_provider(Arc::new(crate::skills::SkillReadProvider::new(
                Arc::clone(skills),
                Arc::clone(&registry),
            )))
            .context("cannot add skill_read to this daemon's tools")?,
        None => tools,
    };
    let audit = DaemonAudit::from_config(&audit_config)?;
    // With executors on, agent shell commands are handed to one. The daemon
    // uses an executor that already answers, and otherwise starts its own,
    // which lives until this function returns.
    let (rules, warnings) = config.approval_policy()?;
    for warning in warnings {
        eprintln!("xshelld: approval policy: {warning}");
    }
    let context_name = context.as_ref().map(|source| source.0.name().to_owned());
    let execution = ExecutionCoordinator::with_policy(
        Arc::clone(&registry),
        audit,
        DaemonPolicy {
            context,
            protected_paths: [
                Some(state_directory.clone()),
                config_path.clone(),
                audit_config.directory.clone(),
                Some(crate::control_token_path(&socket)),
            ]
            .into_iter()
            .flatten()
            .chain(config.skills.protected_paths())
            .collect(),
            skills: skills.clone(),
            runner: runner.unwrap_or_else(|| Arc::new(xshell_execution::AmbientRunner)),
            files: files.unwrap_or_else(|| Arc::new(xshell_execution::DirectOpener)),
            ..daemon_policy(
                &config,
                rules,
                tools,
                credential_routes,
                // The block classes plus this daemon's own state, config and
                // audit directories (F24).
                // The control token beside the socket is blocked too, in case
                // the socket lives outside the state directory (F27).
                with_blocked_file(
                    config.protected_paths(
                        Some(&state_directory),
                        config_path.as_deref(),
                        audit_config.directory.as_deref(),
                    ),
                    &crate::control_token_path(&socket),
                ),
            )?
        },
    );
    let ptys = PtyCoordinator::with_registry(Arc::clone(&registry));

    // Orphaned descendants are re-parented to the daemon, so a child that
    // double-forks is still recognised as one (F27). The daemon then owes
    // them a wait: the reaper collects them, leaving alone the children the
    // daemon waits on itself (F30). It starts before any child is spawned.
    if xshell_platform::become_child_subreaper() {
        xshell_platform::children::start_orphan_reaper();
    }
    let _socket_lock = prepare_socket(&socket)?;
    // A fresh token for this run, written before the socket accepts anyone
    // (F27). Clients read it from beside the socket.
    let control_token = Arc::new(crate::write_new_token(&crate::control_token_path(&socket))?);
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("cannot bind session socket {}", socket.display()))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let identity = registry.lock_recover();
    println!("xshelld listening on {}", socket.display());
    println!(
        "host: {} ({}) user: {}",
        identity.host_alias(),
        identity.host_id(),
        identity.user()
    );
    drop(identity);
    println!("max approval: {}", execution.max_approval());
    println!("provided tools: {}", describe_tools(execution.tools()));
    println!(
        "context provider: {}",
        context_name.as_deref().unwrap_or("none")
    );
    match &skills {
        None => println!("skills: off"),
        Some(skills) => {
            let (line, warnings) = skills.startup_report();
            println!("skills: {line}");
            for warning in warnings {
                eprintln!("xshelld: {warning}");
            }
        }
    }
    println!("max limits: {}", execution.max_limits().summary());
    println!(
        "budgets: {} sessions, {} concurrent turns",
        config.max_sessions,
        execution.max_concurrent_turns()
    );
    println!(
        "audit: {}",
        match (execution.audit().enabled(), execution.audit().required()) {
            (false, _) => "disabled".to_owned(),
            (true, true) => "required (execution-boundary)".to_owned(),
            (true, false) => "best-effort (execution-boundary)".to_owned(),
        }
    );
    println!(
        "terminal stream capture: {}",
        match execution.audit().terminal_stream() {
            None => "off (lifecycle only)".to_owned(),
            Some(policy) => match policy.max_bytes {
                None => "on (unbounded)".to_owned(),
                Some(bytes) => format!("on ({bytes} bytes per job)"),
            },
        }
    );

    let shutdown = install_shutdown_handler()?;
    listener.set_nonblocking(true)?;
    let connections = Arc::new(Connections::default());

    loop {
        if shutdown.try_recv().is_ok() {
            break;
        }
        match listener.accept() {
            Ok((stream, _address)) => {
                if let Err(error) = stream.set_nonblocking(false) {
                    eprintln!("xshelld: cannot configure accepted client socket: {error}");
                    continue;
                }
                // The daemon runs commands as the invoking user. Socket mode
                // is not a sufficient control on every platform, so verify
                // the peer explicitly before reading a single request byte.
                if let Err(error) = xshell_platform::require_same_user(&stream, "session") {
                    eprintln!("xshelld: {error:#}");
                    continue;
                }
                // Who the connection is, as the kernel reports it. Sessions
                // belong to an account, and this is the only source of
                // which: nothing a client sends says who it is.
                let owner = match xshell_platform::peer_uid(&stream) {
                    Ok(owner) => owner,
                    Err(error) => {
                        eprintln!("xshelld: cannot identify a client's account: {error:#}");
                        continue;
                    }
                };
                // A process the daemon started (an agent `run_shell` child, a
                // `$` command, a terminal job, or anything they spawned) may
                // never control the daemon, whatever it presents (F27). The
                // daemon's own in-process connections are allowed.
                //
                // Fail closed: a peer whose process cannot be identified is
                // treated as one of the daemon's own descendants. No process
                // has pid 0; the kernel reports it for a peer it cannot name.
                let own_pid = std::process::id();
                let peer_is_descendant = xshell_platform::peer_pid(&stream).map_or(true, |pid| {
                    pid == 0 || (pid != own_pid && xshell_platform::is_descendant_of(pid, own_pid))
                });
                let Some(place) = connections.admit(peer_is_descendant) else {
                    refuse_connection(stream);
                    continue;
                };
                let registry = Arc::clone(&registry);
                let execution = execution.clone();
                let ptys = ptys.clone();
                let control_token = Arc::clone(&control_token);
                thread::spawn(move || {
                    let _place = place;
                    if let Err(error) = handle_client(
                        stream,
                        registry,
                        execution,
                        ptys,
                        &control_token,
                        peer_is_descendant,
                        owner,
                    ) {
                        eprintln!("xshelld client error: {error:#}");
                    }
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => eprintln!("xshelld accept error: {error}"),
        }
    }
    execution.stop_accepting_and_cancel();
    let shutdown_started = Instant::now();
    let ptys_drained = ptys.shutdown_all(SHUTDOWN_TIMEOUT);
    let remaining = SHUTDOWN_TIMEOUT.saturating_sub(shutdown_started.elapsed());
    let execution_drained = execution.wait_for_shutdown(remaining);
    let drained = ptys_drained && execution_drained;
    if !drained {
        eprintln!(
            "xshelld: shutdown deadline elapsed; active outcomes require recovery reconciliation"
        );
    }
    execution.audit().close_all(if drained {
        "xshelld shutdown"
    } else {
        "xshelld forced shutdown with unresolved outcomes"
    });
    Ok(())
}

/// What the operator's configuration and the compiled-in tools decide for
/// every turn.
fn daemon_policy(
    config: &SessionConfig,
    rules: xshell_execution::Policy,
    tools: Arc<ToolRegistry>,
    credential_routes: CredentialRoutes,
    blocked_paths: xshell_execution::SensitivePaths,
) -> Result<DaemonPolicy> {
    // Every credential a configured profile names stays out of the shells
    // this daemon starts, whichever session ends up using it.
    for variable in credential_routes.variables() {
        xshell_execution::protect_credential_variable(variable);
    }
    Ok(DaemonPolicy {
        max_approval: config.max_approval,
        max_limits: config.limit_ceiling()?,
        sensitive_paths: config.sensitive_paths(),
        blocked_paths,
        rules,
        compaction: config.compaction.clone(),
        tools,
        max_concurrent_turns: config.max_concurrent_turns,
        credential_routes,
        // Compiled in, not configured: set by `Daemon::with_context`.
        context: None,
        shell: config.shell.clone(),
        // Set by the caller, which knows the paths in use.
        protected_paths: Vec::new(),
        skills: None,
        // Set by the caller when executors are on.
        runner: Arc::new(xshell_execution::AmbientRunner),
        files: Arc::new(xshell_execution::DirectOpener),
    })
}

/// The startup line naming the provided tools, so an operator can see which
/// tools this build adds and match the identity against audit records.
fn describe_tools(tools: &ToolRegistry) -> String {
    match tools.identity() {
        None => "none".to_owned(),
        Some(identity) => {
            let names: Vec<_> = tools.tools().iter().map(|tool| tool.name()).collect();
            format!("{} ({})", names.join(", "), &identity[..12])
        }
    }
}

fn print_probe(socket: &Path) -> Result<()> {
    let daemon = match crate::SessionClient::probe(socket, env!("CARGO_PKG_VERSION")) {
        Ok(SessionHandshake::Opened {
            protocol_version,
            host_id,
            host_alias,
            user,
        }) => DaemonProbeStatus::Ready {
            protocol_version,
            host_id,
            host_alias,
            user,
        },
        Ok(SessionHandshake::Rejected { code, message }) if code == "protocol_version" => {
            DaemonProbeStatus::Incompatible { code, message }
        }
        Ok(SessionHandshake::Rejected { code, message }) => {
            DaemonProbeStatus::Rejected { code, message }
        }
        Err(error) => DaemonProbeStatus::Unavailable {
            message: format!("{error:#}"),
        },
    };
    let report = DaemonProbeReport {
        schema_version: DAEMON_PROBE_SCHEMA_VERSION,
        binary_version: env!("CARGO_PKG_VERSION").into(),
        supported_protocol_version: SESSION_PROTOCOL_VERSION,
        min_supported_protocol_version: Some(crate::MIN_SESSION_PROTOCOL_VERSION),
        daemon,
    };
    serde_json::to_writer(std::io::stdout().lock(), &report)?;
    println!();
    Ok(())
}

/// Convert SIGINT/SIGTERM into an ordinary main-loop shutdown request. The main
/// thread owns admission stop, worker cleanup, persistence, and audit closure.
fn install_shutdown_handler() -> Result<mpsc::Receiver<()>> {
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ])
    .context("cannot install xshelld shutdown signals")?;
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("xshelld-shutdown".into())
        .spawn(move || {
            if signals.forever().next().is_some() {
                let _ = sender.send(());
            }
        })
        .context("cannot spawn xshelld shutdown handler")?;
    Ok(receiver)
}

fn resolve_config_path(explicit: Option<PathBuf>) -> Result<Option<PathBuf>> {
    if explicit.is_some() {
        return Ok(explicit);
    }
    if let Some(path) = std::env::var_os("XSHELL_CONFIG") {
        return Ok(Some(PathBuf::from(path)));
    }
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(None);
    };
    let path = PathBuf::from(home).join(".config/xshell/config.toml");
    Ok(path.exists().then_some(path))
}

/// Build the service definition describing how this binary should be run.
///
/// The program path is this executable rather than whatever happens to be on
/// `PATH`, so installing from a freshly bootstrapped binary registers that
/// binary. The configuration path is pinned because a launchd agent or systemd
/// user unit does not inherit the shell environment that normally supplies
/// `XSHELL_CONFIG`.
fn service_definition(config_path: Option<&Path>) -> Result<(ServiceDefinition, PathBuf)> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is required to locate this user's service directory")?;
    let program = std::env::current_exe().context("cannot determine the running xshelld path")?;
    let program = program.canonicalize().unwrap_or(program);
    let log_directory = crate::model::service_log_directory()
        .context("HOME is required to locate this user's service directory")?;
    Ok((
        ServiceDefinition {
            program,
            config: config_path.map(Path::to_path_buf),
            log_directory,
        },
        home,
    ))
}

fn run_service_command(
    command: &ServiceCommand,
    config_path: Option<&Path>,
    socket: Option<&Path>,
) -> Result<()> {
    let manager = ServiceManager::detect()?;
    let (definition, home) = service_definition(config_path)?;
    let uid = xshell_platform::effective_uid();
    let unit_path = manager.unit_path(&home);

    match command {
        ServiceCommand::Install => {
            definition.validate().map_err(anyhow::Error::msg)?;
            make_way_for_service(manager, uid, &unit_path, socket)?;
            let plan = manager.install_plan(&home, uid, &definition);
            if let Some(parent) = plan.unit_path.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("cannot create unit directory {}", parent.display())
                })?;
            }
            fs::create_dir_all(&definition.log_directory).with_context(|| {
                format!(
                    "cannot create log directory {}",
                    definition.log_directory.display()
                )
            })?;
            fs::write(&plan.unit_path, &plan.unit_contents)
                .with_context(|| format!("cannot write {}", plan.unit_path.display()))?;
            fs::set_permissions(&plan.unit_path, fs::Permissions::from_mode(0o600))?;
            println!("wrote {}", plan.unit_path.display());
            println!("runs: {}", definition.program_arguments().join(" "));
            if definition.config.is_none() {
                println!(
                    "note: no configuration file was found, so the service runs with built-in \
                     defaults; create ~/.config/xshell/config.toml and reinstall to pin one"
                );
            }
            for spec in &plan.activate {
                ServiceManager::run(spec)?;
            }
            report_service_state(manager, uid, &unit_path, Expect::Running)?;
            report_daemon_readiness(socket);
            report_persistence_caveat(manager);
            Ok(())
        }
        ServiceCommand::Uninstall => {
            let (teardown, reload) = manager.uninstall_commands(uid);
            for spec in &teardown {
                ServiceManager::run(spec)?;
            }
            match fs::remove_file(&unit_path) {
                Ok(()) => println!("removed {}", unit_path.display()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    println!("no unit at {}", unit_path.display());
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot remove {}", unit_path.display()));
                }
            }
            for spec in &reload {
                ServiceManager::run(spec)?;
            }
            Ok(())
        }
        ServiceCommand::Status => {
            let state = report_service_state(manager, uid, &unit_path, Expect::Settled)?;
            if let Some(pid) = socket.and_then(|socket| outside_daemon(socket, &state)) {
                println!(
                    "note: another xshelld (process {pid}) is running outside the service; \
                     `xshelld service restart` offers to replace it"
                );
            } else if matches!(state, ServiceState::Running { .. }) {
                report_daemon_readiness(socket);
            }
            Ok(())
        }
        ServiceCommand::Start | ServiceCommand::Stop | ServiceCommand::Restart => {
            let (verb, expect) = match command {
                ServiceCommand::Start => (ServiceVerb::Start, Expect::Running),
                ServiceCommand::Stop => (ServiceVerb::Stop, Expect::NotRunning),
                _ => (ServiceVerb::Restart, Expect::Running),
            };
            if !unit_path.exists() {
                bail!(
                    "no {} unit at {}; run `xshelld service install` first",
                    manager.name(),
                    unit_path.display()
                );
            }
            if expect == Expect::Running {
                make_way_for_service(manager, uid, &unit_path, socket)?;
            }
            for spec in &manager.verb_commands(verb, uid, &unit_path) {
                ServiceManager::run(spec)?;
            }
            report_service_state(manager, uid, &unit_path, expect)?;
            if expect == Expect::Running {
                report_daemon_readiness(socket);
            }
            Ok(())
        }
    }
}

/// The process serving `socket` when it is not the service's own daemon: one
/// started by hand, say. It holds the state directory, so the service's
/// daemon exits each time it starts.
fn outside_daemon(socket: &Path, state: &ServiceState) -> Option<u32> {
    let stream = UnixStream::connect(socket).ok()?;
    xshell_platform::require_same_user(&stream, "session").ok()?;
    let serving = xshell_platform::peer_pid(&stream).ok()?;
    match state {
        // Without the service's process there is nothing to compare with.
        ServiceState::Running { pid: None } => None,
        ServiceState::Running { pid: Some(pid) } if *pid == serving => None,
        // The service's daemon, finishing its work.
        ServiceState::Starting { detail } if detail == "deactivating" => None,
        _ => Some(serving),
    }
}

/// Before the service starts, stop a daemon running outside it, if the person
/// agrees. With nobody to ask, say what is in the way and change nothing.
fn make_way_for_service(
    manager: ServiceManager,
    uid: u32,
    unit_path: &Path,
    socket: Option<&Path>,
) -> Result<()> {
    let Some(socket) = socket else {
        return Ok(());
    };
    let (success, output) = ServiceManager::run(&manager.status_command(uid))?;
    let state = manager.parse_state(unit_path.exists(), success, &output);
    let Some(pid) = outside_daemon(socket, &state) else {
        return Ok(());
    };
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        println!("Another xshelld (process {pid}) is running outside the service.");
        print!("Stop it and use the service? Chats that are working are interrupted. [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            return stop_outside_daemon(pid, OUTSIDE_DAEMON_STOP_TIMEOUT);
        }
    }
    bail!(
        "another xshelld (process {pid}) is running outside the service; stop it with \
         `kill {pid}`, then run this again"
    )
}

/// Ask the daemon `pid` to finish its work and exit, and wait until it has.
fn stop_outside_daemon(pid: u32, timeout: Duration) -> Result<()> {
    let target = libc::pid_t::try_from(pid).context("invalid process ID")?;
    // SAFETY: kill(2) takes two integers and has no memory-safety
    // preconditions.
    if unsafe { libc::kill(target, libc::SIGTERM) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).with_context(|| format!("cannot stop process {pid}"));
        }
    }
    let started = Instant::now();
    // SAFETY: as above; signal 0 only asks whether the process exists.
    while unsafe { libc::kill(target, 0) } == 0 {
        if started.elapsed() >= timeout {
            bail!("xshelld (process {pid}) was asked to stop and is still running");
        }
        thread::sleep(SERVICE_SETTLE_INTERVAL);
    }
    println!("stopped process {pid}");
    Ok(())
}

/// What a caller is waiting for the service manager to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// Any state that is not a transition.
    Settled,
    Running,
    NotRunning,
}

impl Expect {
    fn satisfied_by(self, state: &ServiceState) -> bool {
        match self {
            Self::Settled => !state.is_settling(),
            Self::Running => matches!(state, ServiceState::Running { .. }),
            Self::NotRunning => matches!(
                state,
                ServiceState::Stopped | ServiceState::Installed | ServiceState::NotInstalled
            ),
        }
    }
}

/// Poll until the service manager reports what the verb asked for.
///
/// Both service managers return before they have finished acting: `launchctl
/// kickstart` reports success while the process is still being spawned through
/// `xpcproxy`, and `launchctl bootout` returns while the old service is still
/// listed. Reading status once therefore reports the previous state as if it
/// were the result. Bounded, so a unit that never reaches the expected state
/// still answers with whatever it actually is.
fn service_state(
    manager: ServiceManager,
    uid: u32,
    unit_path: &Path,
    expect: Expect,
) -> Result<ServiceState> {
    let spec = manager.status_command(uid);
    let mut state = ServiceState::NotInstalled;
    for attempt in 0..SERVICE_SETTLE_ATTEMPTS {
        let (success, output) = ServiceManager::run(&spec)?;
        state = manager.parse_state(unit_path.exists(), success, &output);
        if expect.satisfied_by(&state) {
            return Ok(state);
        }
        if attempt + 1 < SERVICE_SETTLE_ATTEMPTS {
            thread::sleep(SERVICE_SETTLE_INTERVAL);
        }
    }
    Ok(state)
}

fn report_service_state(
    manager: ServiceManager,
    uid: u32,
    unit_path: &Path,
    expect: Expect,
) -> Result<ServiceState> {
    let state = service_state(manager, uid, unit_path, expect)?;
    println!("service: {} ({})", state, manager.name());
    Ok(state)
}

/// Report whether the started daemon is actually accepting connections.
///
/// A running process is not a serving daemon: `xshelld` binds its socket after
/// launch, so a caller that connects the moment the service manager reports
/// success gets a connection refused. Anything driving this remotely needs to
/// know the difference between "the service manager started something" and
/// "the session fabric is reachable".
fn report_daemon_readiness(socket: Option<&Path>) {
    let Some(socket) = socket else {
        println!("daemon: socket path unknown; run `xshelld probe` to confirm readiness");
        return;
    };
    for attempt in 0..DAEMON_READY_ATTEMPTS {
        if let Ok(SessionHandshake::Opened {
            protocol_version, ..
        }) = crate::SessionClient::probe(socket, env!("CARGO_PKG_VERSION"))
        {
            println!(
                "daemon: ready on {} (protocol {protocol_version})",
                socket.display()
            );
            return;
        }
        if attempt + 1 < DAEMON_READY_ATTEMPTS {
            thread::sleep(SERVICE_SETTLE_INTERVAL);
        }
    }
    println!(
        "daemon: not accepting connections on {} yet; check `xshelld probe` and the service log",
        socket.display()
    );
}

/// Report the one thing that stops a per-user service from surviving logout.
///
/// This matters most for the case the service exists to serve: a daemon
/// installed over SSH is useless if it dies with the installing session.
fn report_persistence_caveat(manager: ServiceManager) {
    match manager {
        ServiceManager::Systemd => {
            let user = system_user();
            let Ok((_, output)) = ServiceManager::run(&ServiceManager::linger_command(&user))
            else {
                return;
            };
            if ServiceManager::parse_linger(&output) == Some(false) {
                println!(
                    "note: lingering is off for {user}, so this service stops when your last \
                     session ends; run `loginctl enable-linger {user}` to keep it running for \
                     remote connections"
                );
            }
        }
        ServiceManager::Launchd => {
            println!(
                "note: launchd user agents run only while this user has an active login session; \
                 a Mac with nobody logged in will not keep xshelld running"
            );
        }
    }
}

fn serve_stdio(socket: &Path) -> Result<()> {
    let stream = UnixStream::connect(socket).with_context(|| {
        format!(
            "cannot connect stdio transport to xshell session service at {}",
            socket.display()
        )
    })?;
    let mut daemon_reader = BufReader::new(stream.try_clone()?);
    let mut daemon_writer = stream;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut client_reader = BufReader::new(stdin.lock());
    let mut client_writer = stdout.lock();

    // The remote client is authenticated by SSH as this user; the proxy
    // presents this host's control token for it, whatever the client sent.
    let local_token = crate::read_token(&crate::control_token_path(socket))?;
    while let Some(line) = read_request_line(&mut client_reader)? {
        let mut request: ClientRequest =
            serde_json::from_str(&line).context("invalid stdio request")?;
        if let ClientRequest::Open { token, .. } = &mut request {
            *token = Some(local_token.clone());
        }
        if let Some(response) =
            reject_remote_request(&request, &mut daemon_reader, &mut daemon_writer)?
        {
            send(&mut client_writer, &response)?;
            continue;
        }

        serde_json::to_writer(&mut daemon_writer, &request)?;
        daemon_writer.write_all(b"\n")?;
        daemon_writer.flush()?;
        let response_line = read_request_line(&mut daemon_reader)?
            .context("local session daemon closed the stdio proxy connection")?;
        let mut response: ServerResponse =
            serde_json::from_str(&response_line).context("invalid local daemon response")?;
        if let ServerResponse::Catalog { sessions } = &mut response {
            sessions.retain(|session| session.visibility == crate::Visibility::Fabric);
        }
        send(&mut client_writer, &response)?;
    }
    Ok(())
}

fn serve_pty_stdio(socket: &Path) -> Result<()> {
    let stream = UnixStream::connect(socket).with_context(|| {
        format!(
            "cannot connect PTY transport to xshell session service at {}",
            socket.display()
        )
    })?;
    let mut daemon_reader = BufReader::new(stream.try_clone()?);
    let mut daemon_writer = stream;
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut client_reader = BufReader::new(stdin);
    let mut client_writer = stdout.lock();

    let mut ticket = String::new();
    // Bounded: a ticket is at most 128 bytes, and what feeds this is whatever
    // the other end of an ssh connection sends (F26).
    client_reader
        .by_ref()
        .take(MAX_TICKET_BYTES as u64 + 2)
        .read_line(&mut ticket)
        .context("cannot read PTY stream ticket")?;
    let ticket = ticket.trim_end_matches(['\r', '\n']);
    if ticket.is_empty() || ticket.len() > MAX_TICKET_BYTES {
        bail!("invalid PTY stream ticket");
    }
    // A PTY stream is claimed on an authenticated connection only (F27).
    let local_token = crate::read_token(&crate::control_token_path(socket))?;
    send_request(
        &mut daemon_writer,
        &ClientRequest::open_with_token(env!("CARGO_PKG_VERSION"), local_token),
    )?;
    match receive_response(&mut daemon_reader)? {
        ServerResponse::Opened { .. } => {}
        response => bail!("PTY proxy could not open daemon connection: {response:?}"),
    }
    send_request(
        &mut daemon_writer,
        &ClientRequest::PtyClaim {
            ticket: ticket.to_owned(),
        },
    )?;
    match receive_response(&mut daemon_reader)? {
        ServerResponse::PtyClaimed => {
            write_server_frame(&mut client_writer, &ServerPtyFrame::Ready)?;
        }
        ServerResponse::Error { message, .. } => {
            write_server_frame(&mut client_writer, &ServerPtyFrame::Error(message))?;
            return Ok(());
        }
        response => bail!("unexpected PTY claim response: {response:?}"),
    }

    let upload = thread::spawn(move || std::io::copy(&mut client_reader, &mut daemon_writer));
    copy_and_flush(&mut daemon_reader, &mut client_writer)?;
    drop(client_writer);
    let _ = upload.join();
    Ok(())
}

fn copy_and_flush(reader: &mut impl Read, writer: &mut impl Write) -> Result<()> {
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        writer.write_all(&buffer[..count])?;
        writer.flush()?;
    }
}

fn receive_response(reader: &mut impl BufRead) -> Result<ServerResponse> {
    let line = read_request_line(reader)?.context("session daemon closed the connection")?;
    serde_json::from_str(&line).context("invalid session daemon response")
}

fn reject_remote_request(
    request: &ClientRequest,
    daemon_reader: &mut BufReader<UnixStream>,
    daemon_writer: &mut UnixStream,
) -> Result<Option<ServerResponse>> {
    if matches!(request, ClientRequest::PtyClaim { .. }) {
        return Ok(Some(ServerResponse::Error {
            code: "dedicated_pty_connection_required".into(),
            message: "PTY tickets may only be claimed through serve-pty-stdio".into(),
        }));
    }
    // A turn record holds the turn's answer whatever its session's
    // visibility, and headless job commands run on the daemon's own host.
    // The skill store is the operator's, on this host (§5.1).
    if request.is_skill_management() {
        return Ok(Some(ServerResponse::Error {
            code: "local_only".into(),
            message: "skills can only be managed on the session host".into(),
        }));
    }
    if matches!(request, ClientRequest::LocateTurn { .. }) {
        return Ok(Some(ServerResponse::Error {
            code: "local_only".into(),
            message: "turns can only be looked up on the session host".into(),
        }));
    }
    if matches!(
        request,
        ClientRequest::Create { session }
            if session.visibility == crate::Visibility::HostOnly
    ) {
        return Ok(Some(remote_visibility_error()));
    }
    let selector = match request {
        ClientRequest::Attach { selector, .. } | ClientRequest::Switch { selector, .. } => {
            Some(selector.as_str())
        }
        ClientRequest::Close {
            selector: Some(selector),
        } => Some(selector.as_str()),
        ClientRequest::CompleteShell { session_id, .. } => Some(session_id.as_str()),
        ClientRequest::Rename { session_id, .. } => Some(session_id.as_str()),
        ClientRequest::ViewSource { session_id, .. } => Some(session_id.as_str()),
        ClientRequest::UploadImage { session_id, .. } => Some(session_id.as_str()),
        ClientRequest::AttachImage { session_id, .. } => Some(session_id.as_str()),
        ClientRequest::ViewImage { session_id, .. } => Some(session_id.as_str()),
        ClientRequest::PtyStart { session_id, .. } => Some(session_id.as_str()),
        ClientRequest::PtyAttach { session_id, .. } => Some(session_id.as_str()),
        ClientRequest::PtyClose { session_id } => Some(session_id.as_str()),
        _ => None,
    };
    let Some(selector) = selector else {
        return Ok(None);
    };

    serde_json::to_writer(&mut *daemon_writer, &ClientRequest::List)?;
    daemon_writer.write_all(b"\n")?;
    daemon_writer.flush()?;
    let line = read_request_line(daemon_reader)?
        .context("local session daemon closed during visibility check")?;
    let response: ServerResponse = serde_json::from_str(&line)?;
    let visible = matches!(
        response,
        ServerResponse::Catalog { sessions }
            if sessions.iter().any(|session| {
                session.visibility == crate::Visibility::Fabric
                    && (session.id == selector || session.name == selector)
            })
    );
    Ok((!visible).then(remote_visibility_error))
}

fn remote_visibility_error() -> ServerResponse {
    ServerResponse::Error {
        code: "remote_session_not_visible".into(),
        message: "session is unavailable through the remote transport".into(),
    }
}

fn load_config(path: Option<&Path>) -> Result<ConfigFile> {
    let Some(path) = path else {
        return Ok(ConfigFile::default());
    };
    let source = fs::read_to_string(path)
        .with_context(|| format!("cannot read configuration file {}", path.display()))?;
    crate::parse_config_toml(&source)
        .with_context(|| format!("invalid configuration file {}", path.display()))
}

fn handle_client(
    stream: UnixStream,
    registry: Arc<Mutex<SessionRegistry>>,
    execution: ExecutionCoordinator,
    ptys: PtyCoordinator,
    control_token: &str,
    peer_is_descendant: bool,
    owner: u32,
) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let Some(line) = read_client_request(&mut reader, Some(OPEN_TIMEOUT))? else {
        return Ok(());
    };
    let request: ClientRequest = serde_json::from_str(&line).context("invalid open request")?;
    let ClientRequest::Open {
        protocol_version,
        min_protocol_version,
        client_version: _,
        token,
    } = request
    else {
        send_error(
            &mut writer,
            "protocol",
            "first request must open a connection",
        )?;
        return Ok(());
    };
    // The newest version both sides speak. A client that names no minimum
    // speaks only the one version.
    let client_min = min_protocol_version.unwrap_or(protocol_version);
    let Some(negotiated) = crate::negotiate_protocol(client_min, protocol_version) else {
        let client = if client_min == protocol_version {
            format!("session protocol {protocol_version}")
        } else {
            format!("session protocols {client_min} to {protocol_version}")
        };
        send_error(
            &mut writer,
            "protocol_version",
            &format!(
                "client speaks {client} but this xshelld speaks {} to \
                 {SESSION_PROTOCOL_VERSION}; xshell and xshelld are builds too far apart — \
                 upgrade the older of the two (restart xshelld after upgrading it)",
                crate::MIN_SESSION_PROTOCOL_VERSION
            ),
        )?;
        return Ok(());
    };
    if peer_is_descendant {
        send_error(
            &mut writer,
            "forbidden_descendant",
            "this process was started by the xshelld it is connecting to (an agent \
             command, a `$` command, a PTY job, or something they started, such as a \
             tmux server), and processes a session host started may not control it, so \
             an agent's commands cannot answer their own approvals; run `xshell` from a \
             terminal outside xshell instead (see docs/session-fabric.md)",
        )?;
        return Ok(());
    }
    // Without a token the connection may learn only what a probe learns;
    // a wrong token is refused outright (F27).
    let authenticated = match &token {
        Some(token) if tokens_match(token, control_token) => true,
        Some(_) => {
            send_error(
                &mut writer,
                "unauthorized",
                "the control token is not this session host's",
            )?;
            return Ok(());
        }
        None => false,
    };

    let client_id = Uuid::new_v4().to_string();
    {
        let registry = registry.lock_recover();
        send(
            &mut writer,
            &ServerResponse::Opened {
                protocol_version: negotiated,
                client_id: client_id.clone(),
                host_id: registry.host_id().to_owned(),
                host_alias: registry.host_alias().to_owned(),
                user: registry.user().to_owned(),
            },
        )?;
    }

    let mut attached_session: Option<String> = None;
    let result = loop {
        let line = match read_client_request(&mut reader, None) {
            Ok(line) => line,
            Err(error) => break Err(error),
        };
        let Some(line) = line else {
            break Ok(());
        };
        let request: ClientRequest = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                if let Err(error) = send_error(&mut writer, "invalid_request", &error.to_string()) {
                    break Err(error);
                }
                continue;
            }
        };
        if !authenticated {
            if let Err(error) = send_error(
                &mut writer,
                "unauthorized",
                "this connection did not present the session host's control token",
            ) {
                break Err(error);
            }
            continue;
        }
        if let ClientRequest::PtyClaim { ticket } = request {
            let claim = match ptys.claim(&ticket) {
                Ok(claim) => claim,
                Err(error) => {
                    if let Err(error) =
                        send_error(&mut writer, "pty_claim_failed", &format!("{error:#}"))
                    {
                        break Err(error);
                    }
                    continue;
                }
            };
            if let Err(error) = send(&mut writer, &ServerResponse::PtyClaimed) {
                ptys.release_claim(&claim);
                break Err(error);
            }
            let served = serve_claimed_pty(&mut reader, &mut writer, &ptys, &claim);
            ptys.release_claim(&claim);
            break served;
        }
        let response = process_request(
            request,
            &registry,
            &execution,
            &ptys,
            &client_id,
            owner,
            &mut attached_session,
        );
        let sent = match response {
            // An older client gets only the events its version has.
            Ok(ServerResponse::Events { batch }) => send(
                &mut writer,
                &ServerResponse::Events {
                    batch: batch.for_protocol(negotiated),
                },
            ),
            Ok(response) => send(&mut writer, &response),
            Err(error) => {
                // A spent daemon-wide budget has its own code, so a client
                // can tell "try later" from a failure.
                let code = if error
                    .chain()
                    .any(|cause| cause.is::<crate::CapacityExhausted>())
                {
                    "capacity"
                } else if error
                    .chain()
                    .any(|cause| cause.is::<crate::ApprovalUnauthorized>())
                {
                    "approval_unauthorized"
                } else {
                    "request_failed"
                };
                send_error(&mut writer, code, &format!("{error:#}"))
            }
        };
        if let Err(error) = sent {
            break Err(error);
        }
    };
    detach_on_disconnect(
        &registry,
        &execution,
        &ptys,
        &client_id,
        attached_session.as_deref(),
    );
    result
}

fn serve_claimed_pty(
    reader: &mut BufReader<UnixStream>,
    writer: &mut UnixStream,
    ptys: &PtyCoordinator,
    claim: &PtyClaim,
) -> Result<()> {
    let mut cursor = claim.cursor;
    loop {
        let mut descriptor = libc::pollfd {
            fd: reader.get_ref().as_raw_fd(),
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        };
        // SAFETY: `descriptor` is one initialized `pollfd`, matching the count of 1.
        let polled = unsafe { libc::poll(&mut descriptor, 1, 0) };
        if polled < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error).context("PTY stream poll failed");
            }
        } else if !reader.buffer().is_empty() || descriptor.revents & libc::POLLIN != 0 {
            match read_client_frame(reader)? {
                ClientPtyFrame::Input(bytes) => {
                    ptys.write_claimed(claim, bytes)?;
                }
                ClientPtyFrame::Resize(updated) => ptys.resize_claimed(claim, updated)?,
                ClientPtyFrame::Close => {
                    ptys.release_claim(claim);
                    write_server_frame(writer, &ServerPtyFrame::Detached)?;
                    return Ok(());
                }
            }
        } else if descriptor.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Ok(());
        }

        let result = match ptys.read_claimed(claim, cursor, 40) {
            Ok(result) => result,
            Err(error) => {
                let message = format!("{error:#}");
                let _ = write_server_frame(writer, &ServerPtyFrame::Error(message));
                return Ok(());
            }
        };
        cursor = result.offset.saturating_add(result.output.len() as u64);
        if !result.output.is_empty() {
            write_server_frame(
                writer,
                &ServerPtyFrame::Output {
                    offset: result.offset,
                    bytes: result.output,
                },
            )?;
        }
        if let Some(status) = result.status {
            write_server_frame(writer, &ServerPtyFrame::Exit(status))?;
            return Ok(());
        }
    }
}

fn process_request(
    request: ClientRequest,
    registry: &Arc<Mutex<SessionRegistry>>,
    execution: &ExecutionCoordinator,
    ptys: &PtyCoordinator,
    client_id: &str,
    owner: u32,
    attached_session: &mut Option<String>,
) -> Result<ServerResponse> {
    // A session belongs to one account. A request that names a session by
    // ID is served only for a session the connection's account owns;
    // another account's is reported as one that does not exist. The
    // requests that name one by selector resolve it among the owner's
    // sessions below.
    if let Some(session_id) = request.session_id() {
        registry.lock_recover().require_owner(owner, session_id)?;
    }
    match request {
        request @ (ClientRequest::SkillInspect { .. }
        | ClientRequest::SkillInstall { .. }
        | ClientRequest::SkillList
        | ClientRequest::SkillVerify { .. }
        | ClientRequest::SkillRemove { .. }) => Ok(match execution.skills() {
            Some(skills) => skills.handle(request)?,
            None => ServerResponse::Error {
                code: "skills_disabled".into(),
                message: "skills are off on this session host: set \
                          session_fabric.skills.enabled = true and allowed_signers, then restart it"
                    .into(),
            },
        }),
        ClientRequest::List => {
            let mut sessions = registry.lock_recover().list_as(owner);
            for session in &mut sessions {
                session.activity = session_activity(execution, ptys, &session.id);
            }
            Ok(ServerResponse::Catalog { sessions })
        }
        ClientRequest::Create {
            session: mut creation,
        } => {
            if creation.cwd == Path::new("~") {
                let home = std::env::var_os("HOME").context("HOME is not set on session host")?;
                creation.cwd = PathBuf::from(home)
                    .canonicalize()
                    .context("cannot resolve session host home directory")?;
            }
            execution.check_session_tools(&creation.tools)?;
            // Resolved against the canonical working directory, and stored
            // resolved: what the session shows and audits is what is
            // enforced.
            creation.cwd = xshell_execution::validate_working_directory_through(
                execution.files().as_ref(),
                &creation.cwd,
            )?;
            creation.shell = execution.resolve_shell(&creation.shell, &creation.cwd)?;
            execution.check_model_binding(&creation.model)?;
            let skills = execution.resolve_skills(&creation)?;
            let session = registry
                .lock_recover()
                .create_as(owner, client_id, creation, skills)?;
            if let Some(previous) = attached_session.take() {
                detach_session(registry, execution, ptys, client_id, &previous)?;
            }
            *attached_session = Some(session.descriptor.id.clone());
            Ok(ServerResponse::Created {
                session: with_activity(session, execution, ptys),
            })
        }
        ClientRequest::Attach { selector, role } => {
            if attached_session.is_some() {
                bail!("detach the current session before attaching another one");
            }
            let session = registry
                .lock_recover()
                .attach_as(owner, client_id, &selector, role)?;
            *attached_session = Some(session.descriptor.id.clone());
            Ok(ServerResponse::Attached {
                session: with_activity(session, execution, ptys),
                role,
            })
        }
        ClientRequest::Switch { selector, role } => {
            let session = registry
                .lock_recover()
                .attach_as(owner, client_id, &selector, role)?;
            if let Some(previous) = attached_session.take()
                && previous != session.descriptor.id
            {
                detach_session(registry, execution, ptys, client_id, &previous)?;
            }
            *attached_session = Some(session.descriptor.id.clone());
            Ok(ServerResponse::Attached {
                session: with_activity(session, execution, ptys),
                role,
            })
        }
        ClientRequest::Update {
            session_id,
            model,
            cwd,
            history,
        } => {
            if attached_session.as_deref() != Some(session_id.as_str()) {
                bail!("the requested session is not this connection's current session");
            }
            if execution.active_turn(&session_id).is_some() {
                bail!("cannot replace session state while a turn is active");
            }
            // A binding the session already has is not new: a client echoing
            // it back with a changed directory or conversation must not be
            // refused because the configuration changed since. Its turns are
            // still checked when they start.
            if registry
                .lock_recover()
                .snapshot(&session_id)?
                .descriptor
                .model
                != model
            {
                execution.check_model_binding(&model)?;
            }
            if ptys.has_session(&session_id) {
                let cwd = xshell_execution::validate_working_directory_through(
                    execution.files().as_ref(),
                    &cwd,
                )?;
                let snapshot = registry.lock_recover().snapshot(&session_id)?;
                if snapshot.descriptor.model == model
                    && snapshot.descriptor.cwd == cwd
                    && snapshot.history == history
                {
                    return Ok(ServerResponse::Updated {
                        session: descriptor_with_activity(snapshot.descriptor, execution, ptys),
                    });
                }
                bail!("cannot replace session state while a PTY is active");
            }
            let session =
                registry
                    .lock_recover()
                    .update(client_id, &session_id, model, cwd, history)?;
            Ok(ServerResponse::Updated {
                session: descriptor_with_activity(session, execution, ptys),
            })
        }
        ClientRequest::Snapshot { session_id } => {
            require_current(attached_session, &session_id)?;
            let session = registry.lock_recover().snapshot(&session_id)?;
            Ok(ServerResponse::Snapshot {
                session: with_activity(session, execution, ptys),
            })
        }
        ClientRequest::Submit {
            session_id,
            input,
            approval,
            limits,
            policy,
        } => {
            require_current(attached_session, &session_id)?;
            if ptys.has_session(&session_id) {
                bail!("cannot start a turn while a PTY is active");
            }
            let overlay = policy
                .map(|config| xshell_execution::Policy::parse(&config))
                .transpose()
                .context("invalid client approval policy")?
                .map(|(overlay, _warnings)| overlay);
            let submitted = execution.submit(&session_id, input, approval, limits, overlay)?;
            Ok(ServerResponse::Accepted {
                turn_id: submitted.turn_id,
                approval_key: submitted.approval_key,
            })
        }
        ClientRequest::Events {
            session_id,
            after_sequence,
            wait_ms,
        } => {
            require_current(attached_session, &session_id)?;
            Ok(ServerResponse::Events {
                batch: execution.events(&session_id, after_sequence, wait_ms),
            })
        }
        ClientRequest::Approve {
            session_id,
            reply,
            approval_key,
        } => {
            require_current(attached_session, &session_id)?;
            execution.approve(&session_id, reply, approval_key.as_deref())?;
            Ok(ServerResponse::ApprovalAccepted)
        }
        ClientRequest::Cancel {
            session_id,
            turn_id,
        } => {
            require_current(attached_session, &session_id)?;
            execution.cancel(&session_id, &turn_id)?;
            Ok(ServerResponse::CancellationAccepted)
        }
        ClientRequest::LocateTurn { turn_id } => {
            let location = execution.locate_turn(&turn_id)?;
            // A turn is its session's owner's. The record of a turn whose
            // session has since been closed names no owner, so it is shown
            // only to the account the daemon runs as, which was the only
            // one served when such records were all there were.
            let session_id = location.active_session_id.as_deref().or(location
                .record
                .as_ref()
                .map(|record| record.session_id.as_str()));
            let registry = registry.lock_recover();
            let owned = match session_id.map(|id| registry.owner_of(id)) {
                Some(Ok(session_owner)) => session_owner == owner,
                _ => owner == registry.own_uid(),
            };
            drop(registry);
            if !owned {
                bail!(
                    "unknown turn {turn_id:?}; its record may have been removed, or it never \
                     ran here"
                );
            }
            Ok(ServerResponse::TurnLocated { location })
        }
        ClientRequest::CompleteShell {
            session_id,
            line,
            cursor,
        } => {
            let cwd = registry
                .lock_recover()
                .snapshot(&session_id)?
                .descriptor
                .cwd;
            Ok(ServerResponse::ShellCompletions {
                result: complete_shell_bounded(line, cursor, cwd)?,
            })
        }
        ClientRequest::ViewSource { session_id, path } => {
            require_current(attached_session, &session_id)?;
            let cwd = registry
                .lock_recover()
                .snapshot(&session_id)?
                .descriptor
                .cwd;
            Ok(ServerResponse::ViewSource {
                resource: load_view_resource_bounded(execution.files(), path, cwd)?,
            })
        }
        ClientRequest::UploadImage {
            session_id,
            data,
            label,
        } => {
            require_current(attached_session, &session_id)?;
            let model = registry
                .lock_recover()
                .snapshot(&session_id)?
                .descriptor
                .model;
            if !model.vision {
                bail!(
                    "this session's model is not configured for images; set `vision = true` \
on its model profile to attach images"
                );
            }
            // Base64 is 4 bytes per 3; refuse an oversized upload before
            // decoding it.
            let encoded_limit = crate::MAX_UPLOAD_IMAGE_BYTES.div_ceil(3) * 4;
            if data.len() as u64 > encoded_limit {
                bail!(
                    "the image is larger than the {}-byte limit",
                    crate::MAX_UPLOAD_IMAGE_BYTES
                );
            }
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data.as_bytes())
                .context("the uploaded image is not valid base64")?;
            let store = registry.lock_recover().image_store(&session_id)?;
            let image = xshell_execution::ingest_into(&store, &bytes, &label)?;
            Ok(ServerResponse::ImageStored { image })
        }
        ClientRequest::AttachImage { session_id, path } => {
            require_current(attached_session, &session_id)?;
            let descriptor = registry.lock_recover().snapshot(&session_id)?.descriptor;
            if !descriptor.model.vision {
                bail!(
                    "this session's model is not configured for images; set `vision = true` \
on its model profile to attach images"
                );
            }
            let file = load_image_file_bounded(execution.files(), path, descriptor.cwd)?;
            let label = file.path.file_name().map_or_else(
                || file.path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            let store = registry.lock_recover().image_store(&session_id)?;
            let image = xshell_execution::ingest_into(&store, &file.bytes, &label)?;
            Ok(ServerResponse::ImageStored { image })
        }
        ClientRequest::ViewImage { session_id, path } => {
            require_current(attached_session, &session_id)?;
            let cwd = registry
                .lock_recover()
                .snapshot(&session_id)?
                .descriptor
                .cwd;
            Ok(ServerResponse::ViewImage {
                resource: load_image_file_bounded(execution.files(), path, cwd)?.into(),
            })
        }
        ClientRequest::PtyStart {
            session_id,
            command,
            size,
            terminal_type,
        } => {
            require_current(attached_session, &session_id)?;
            if execution.active_turn(&session_id).is_some() {
                bail!("cannot start a PTY while a turn is active");
            }
            let cwd = registry
                .lock_recover()
                .snapshot(&session_id)?
                .descriptor
                .cwd;
            let audit = PtyAudit {
                handle: execution.audit_handle(&session_id)?,
                stream: execution.audit().terminal_stream(),
            };
            let ticket =
                ptys.start_audited(&session_id, command, &cwd, size, terminal_type, audit)?;
            Ok(ServerResponse::PtyStarted { ticket })
        }
        ClientRequest::PtyAttach {
            session_id,
            after_offset,
        } => {
            require_current(attached_session, &session_id)?;
            Ok(ServerResponse::PtyAttached {
                ticket: ptys.attach(&session_id, after_offset)?,
            })
        }
        ClientRequest::PtyClose { session_id } => {
            require_current(attached_session, &session_id)?;
            if !ptys.terminate_session(&session_id) {
                bail!("session has no interactive process");
            }
            Ok(ServerResponse::PtyClosed)
        }
        ClientRequest::PtyClaim { .. } => bail!("PTY claims require a dedicated connection"),
        ClientRequest::Detach => {
            // Forget the attachment only once the registry has recorded the
            // detach, so a failed save leaves the connection and the
            // registry in agreement (F21).
            let detached = match attached_session.clone() {
                Some(session_id) => {
                    let detached =
                        detach_session(registry, execution, ptys, client_id, &session_id)?;
                    *attached_session = None;
                    detached
                }
                None => None,
            };
            Ok(ServerResponse::Detached {
                session_id: detached,
            })
        }
        ClientRequest::Close { selector } => {
            let selector = selector
                .or_else(|| attached_session.clone())
                .context("close requires a session selector when detached")?;
            let session_id = registry
                .lock_recover()
                .close_as(owner, client_id, &selector)?;
            // Session removal performs the controller-ownership check. Do not
            // terminate work until that authorization has succeeded: another
            // client may legitimately own the requested session.
            ptys.terminate_session(&session_id);
            execution.cancel_and_remove(&session_id);
            execution
                .audit()
                .close_session(&session_id, "session closed");
            if attached_session.as_deref() == Some(session_id.as_str()) {
                *attached_session = None;
            }
            Ok(ServerResponse::Closed { session_id })
        }
        ClientRequest::Rename { session_id, name } => {
            let session = registry
                .lock_recover()
                .rename(client_id, &session_id, name)?;
            Ok(ServerResponse::Updated { session })
        }
        ClientRequest::Open { .. } => bail!("connection is already open"),
    }
}

fn complete_shell_bounded(
    line: String,
    cursor: usize,
    cwd: PathBuf,
) -> Result<crate::ShellCompletionResult> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("xshelld-completion".into())
        .spawn(move || {
            let _ = sender.send(complete_shell(&line, cursor, &cwd));
        })
        .context("cannot start shell completion worker")?;
    receiver
        .recv_timeout(COMPLETION_TIMEOUT)
        .context("shell completion timed out")?
}

fn load_view_resource_bounded(
    files: Arc<dyn xshell_execution::FileOpener>,
    path: PathBuf,
    cwd: PathBuf,
) -> Result<crate::ViewResource> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("xshelld-view-source".into())
        .spawn(move || {
            let _ = sender.send(crate::load_view_resource_through(
                files.as_ref(),
                &path,
                &cwd,
            ));
        })
        .context("cannot start view-source worker")?;
    receiver
        .recv_timeout(VIEW_TIMEOUT)
        .context("view-source acquisition timed out")?
}

/// Read an image file under the same deadline as a view resource.
fn load_image_file_bounded(
    files: Arc<dyn xshell_execution::FileOpener>,
    path: PathBuf,
    cwd: PathBuf,
) -> Result<crate::ImageFile> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("xshelld-view-image".into())
        .spawn(move || {
            let _ = sender.send(crate::load_image_file_through(files.as_ref(), &path, &cwd));
        })
        .context("cannot start image worker")?;
    receiver
        .recv_timeout(VIEW_TIMEOUT)
        .context("reading the image timed out")?
}

fn require_current(attached_session: &Option<String>, session_id: &str) -> Result<()> {
    if attached_session.as_deref() != Some(session_id) {
        bail!("the requested session is not this connection's current session");
    }
    Ok(())
}

fn with_activity(
    mut snapshot: crate::SessionSnapshot,
    execution: &ExecutionCoordinator,
    ptys: &PtyCoordinator,
) -> crate::SessionSnapshot {
    snapshot.descriptor.activity = session_activity(execution, ptys, &snapshot.descriptor.id);
    snapshot
}

fn descriptor_with_activity(
    mut descriptor: crate::SessionDescriptor,
    execution: &ExecutionCoordinator,
    ptys: &PtyCoordinator,
) -> crate::SessionDescriptor {
    descriptor.activity = session_activity(execution, ptys, &descriptor.id);
    descriptor
}

fn session_activity(
    execution: &ExecutionCoordinator,
    ptys: &PtyCoordinator,
    session_id: &str,
) -> SessionActivity {
    ptys.session_activity(session_id)
        .unwrap_or_else(|| execution.activity(session_id))
}

fn detach_on_disconnect(
    registry: &Arc<Mutex<SessionRegistry>>,
    execution: &ExecutionCoordinator,
    ptys: &PtyCoordinator,
    client_id: &str,
    session_id: Option<&str>,
) {
    if let Some(session_id) = session_id
        && let Err(error) = detach_session(registry, execution, ptys, client_id, session_id)
    {
        eprintln!("xshelld detach error: {error:#}");
    }
}

fn detach_session(
    registry: &Arc<Mutex<SessionRegistry>>,
    execution: &ExecutionCoordinator,
    ptys: &PtyCoordinator,
    client_id: &str,
    session_id: &str,
) -> Result<Option<String>> {
    let persistence = registry
        .lock_recover()
        .snapshot(session_id)?
        .descriptor
        .persistence;
    if persistence == PersistenceMode::Ephemeral {
        execution.cancel_and_remove(session_id);
        ptys.terminate_session(session_id);
    }
    registry.lock_recover().detach(client_id, session_id)
}

/// The connections being served, counted so that they can be limited.
#[derive(Default)]
struct Connections {
    /// All connections, and those from the daemon's own descendants.
    served: Mutex<(usize, usize)>,
}

/// One connection's place. Dropping it gives the place back.
struct ConnectionPlace {
    connections: Arc<Connections>,
    descendant: bool,
}

impl Connections {
    /// A place for one more connection, or `None` when its limit is reached.
    fn admit(self: &Arc<Self>, descendant: bool) -> Option<ConnectionPlace> {
        let mut served = self.served.lock_recover();
        if served.0 >= MAX_CONNECTIONS || (descendant && served.1 >= MAX_DESCENDANT_CONNECTIONS) {
            return None;
        }
        served.0 += 1;
        served.1 += usize::from(descendant);
        Some(ConnectionPlace {
            connections: Arc::clone(self),
            descendant,
        })
    }
}

impl Drop for ConnectionPlace {
    fn drop(&mut self) {
        let mut served = self.connections.served.lock_recover();
        served.0 -= 1;
        served.1 -= usize::from(self.descendant);
    }
}

/// Tell a client there is no place for it, without waiting on it.
fn refuse_connection(mut stream: UnixStream) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = send_error(
        &mut stream,
        "busy",
        "this session host is serving as many connections as it allows; close a client \
         and try again",
    );
}

/// Read one request from a client connection.
///
/// `first_byte` bounds the wait for the request to begin; `None` waits for as
/// long as the client stays connected, which is how an idle client looks.
/// Once a request has begun it must be complete within `REQUEST_TIMEOUT`, so a
/// client cannot hold a thread and a growing buffer with a request it never
/// finishes (F26). The socket is left without a read timeout.
fn read_client_request(
    reader: &mut BufReader<UnixStream>,
    first_byte: Option<Duration>,
) -> Result<Option<String>> {
    let read = read_client_request_bytes(reader, first_byte, REQUEST_TIMEOUT);
    // As below, this fails only for a socket whose client has gone.
    let _ = reader.get_ref().set_read_timeout(None);
    let Some(bytes) = read? else {
        return Ok(None);
    };
    Ok(Some(
        String::from_utf8(bytes).context("session request is not UTF-8")?,
    ))
}

fn read_client_request_bytes(
    reader: &mut BufReader<UnixStream>,
    first_byte: Option<Duration>,
    request_timeout: Duration,
) -> Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let mut wait = first_byte;
    let mut deadline = first_byte.map(|wait| Instant::now() + wait);
    loop {
        // macOS refuses this for a socket whose other end has closed. The
        // read below then reports the end of the connection, so the refusal
        // is not an error of its own. The waits passed are never zero, which
        // is the other case that is refused.
        let _ = reader.get_ref().set_read_timeout(wait);
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if bytes.is_empty() {
                    bail!("the client sent no request in time");
                }
                bail!(
                    "the client did not finish a request within {} seconds",
                    request_timeout.as_secs()
                );
            }
            Err(error) => return Err(error).context("cannot read a session request"),
        };
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            bail!("session request exceeds {MAX_REQUEST_BYTES} bytes");
        }
        if bytes.is_empty() {
            // The request has begun: from here it is on the request clock.
            deadline = Some(Instant::now() + request_timeout);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let taken = newline.map_or(available.len(), |newline| newline + 1);
        if bytes.len() + taken > MAX_REQUEST_BYTES + 1 {
            bail!("session request exceeds {MAX_REQUEST_BYTES} bytes");
        }
        bytes.extend_from_slice(&available[..taken]);
        reader.consume(taken);
        if newline.is_some() {
            if bytes.len() > MAX_REQUEST_BYTES {
                bail!("session request exceeds {MAX_REQUEST_BYTES} bytes");
            }
            return Ok(Some(bytes));
        }
        let remaining = deadline
            .expect("set when the request began")
            .saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!(
                "the client did not finish a request within {} seconds",
                request_timeout.as_secs()
            );
        }
        wait = Some(remaining);
    }
}

fn read_request_line(reader: &mut impl BufRead) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    let count = reader
        .by_ref()
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if count == 0 {
        return Ok(None);
    }
    if bytes.len() > MAX_REQUEST_BYTES || bytes.last() != Some(&b'\n') {
        bail!("session request exceeds {MAX_REQUEST_BYTES} bytes");
    }
    Ok(Some(
        String::from_utf8(bytes).context("session request is not UTF-8")?,
    ))
}

fn send(writer: &mut impl Write, response: &ServerResponse) -> Result<()> {
    serde_json::to_writer(&mut *writer, response)?;
    writer.write_all(b"\n")?;
    writer.flush().context("cannot flush session response")
}

fn send_request(writer: &mut impl Write, request: &ClientRequest) -> Result<()> {
    serde_json::to_writer(&mut *writer, request)?;
    writer.write_all(b"\n")?;
    writer.flush().context("cannot flush session request")
}

fn send_error(writer: &mut UnixStream, code: &str, message: &str) -> Result<()> {
    send(
        writer,
        &ServerResponse::Error {
            code: code.to_owned(),
            message: message.to_owned(),
        },
    )
}

/// Make `path` free for this daemon to bind, and return a lock on it that
/// the daemon holds until it exits.
///
/// The lock is what makes this safe between two daemons that start at once
/// with different state directories and the same socket (F33): without it
/// both can find the socket dead, remove it and bind, and one is left
/// listening on a removed socket with its token overwritten.
fn prepare_socket(path: &Path) -> Result<fs::File> {
    let parent = path
        .parent()
        .context("session socket must have a parent directory")?;
    // The socket's parent must be ours and private; otherwise another local
    // user could pre-create the directory (for example under /tmp) and
    // replace or redirect the socket.
    xshell_platform::ensure_secure_directory(parent, "session socket")?;
    let mut lock_name = path
        .file_name()
        .context("session socket must have a file name")?
        .to_owned();
    lock_name.push(".lock");
    let Some(lock) = lock_exclusively(&parent.join(lock_name))? else {
        bail!(
            "another xshelld is already serving {}; stop it first",
            path.display()
        );
    };
    if path.exists() {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.file_type().is_socket() {
            bail!("refusing to replace non-socket path {}", path.display());
        }
        // Only a dead socket is stale. A live one belongs to a running
        // daemon, which this one must not take over (F21).
        if UnixStream::connect(path).is_ok() {
            bail!(
                "another xshelld is already serving {}; stop it first",
                path.display()
            );
        }
        fs::remove_file(path)
            .with_context(|| format!("cannot remove stale session socket {}", path.display()))?;
    }
    Ok(lock)
}

/// `blocked` plus one more file, matched at its resolved absolute path.
fn with_blocked_file(
    blocked: xshell_execution::SensitivePaths,
    file: &Path,
) -> xshell_execution::SensitivePaths {
    let anchored = file
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(file.file_name())
        .map_or_else(|| file.to_path_buf(), |(parent, name)| parent.join(name));
    xshell_execution::SensitivePaths::new(
        blocked
            .patterns()
            .iter()
            .cloned()
            .chain(std::iter::once(anchored.to_string_lossy().into_owned())),
    )
    .with_protected(
        blocked
            .protected()
            .iter()
            .cloned()
            .chain(std::iter::once(file.to_path_buf())),
    )
}

/// Take an exclusive lock on the state directory, so a second daemon cannot
/// load and overwrite the same session state (F21). The lock is released
/// when the returned file is dropped or the process exits, so a daemon that
/// was killed leaves no stale lock behind.
fn lock_state_directory(state_directory: &Path) -> Result<fs::File> {
    lock_exclusively(&state_directory.join("xshelld.lock"))?.with_context(|| {
        format!(
            "another xshelld is already using the state directory {}",
            state_directory.display()
        )
    })
}

/// Create `path` if needed and take an exclusive lock on it without
/// waiting. `None` means another process holds the lock.
fn lock_exclusively(path: &Path) -> Result<Option<fs::File>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    // SAFETY: flock(2) takes a descriptor this function owns and integer
    // flags; it has no memory-safety preconditions.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Ok(None);
        }
        return Err(error).with_context(|| format!("cannot lock {}", path.display()));
    }
    Ok(Some(file))
}

fn load_or_create_host_id(state_directory: &Path) -> Result<String> {
    xshell_platform::ensure_secure_directory(state_directory, "session state")?;
    let path = state_directory.join("host-id");
    if path.exists() {
        let value = fs::read_to_string(&path)?;
        let value = value.trim();
        Uuid::parse_str(value).context("invalid host ID")?;
        return Ok(value.to_owned());
    }
    let value = Uuid::new_v4().to_string();
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = options.open(&path)?;
    writeln!(file, "{value}")?;
    file.sync_all()?;
    Ok(value)
}

fn system_hostname() -> String {
    // `c_char` is `i8` on x86_64 but `u8` on aarch64 Linux; spell the element
    // type through libc so this compiles on every supported target.
    let mut buffer = [0 as libc::c_char; 256];
    // SAFETY: `buffer` is writable for the length passed, one byte short of its size, so the
    // zeroed last byte always terminates the name.
    if unsafe { libc::gethostname(buffer.as_mut_ptr(), buffer.len() - 1) } == 0 {
        // SAFETY: gethostname succeeded, and the buffer's last byte is still NUL, so `buffer`
        // holds a NUL-terminated string that lives for this borrow.
        let hostname = unsafe { CStr::from_ptr(buffer.as_ptr()) };
        if let Ok(hostname) = hostname.to_str() {
            return hostname.to_owned();
        }
    }
    "localhost".to_owned()
}

fn validate_host_alias(alias: String) -> Result<String> {
    let alias = alias.trim();
    if alias.is_empty() {
        bail!("host alias must not be empty");
    }
    if alias
        .chars()
        .any(|character| character.is_control() || matches!(character, ':' | '/' | '#'))
    {
        bail!("host alias must not contain control characters, ':', '/', or '#'");
    }
    Ok(alias.to_owned())
}

fn system_user() -> String {
    // SAFETY: geteuid(2) takes no arguments and cannot fail.
    std::env::var("USER").unwrap_or_else(|_| unsafe { libc::geteuid() }.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read one request from `reader` with a short request clock.
    fn read_bytes(
        reader: &mut BufReader<UnixStream>,
        first_byte: Option<Duration>,
    ) -> Result<Option<Vec<u8>>> {
        read_client_request_bytes(reader, first_byte, Duration::from_millis(300))
    }

    #[test]
    fn skills_are_not_managed_through_the_ssh_proxy() {
        for request in [
            ClientRequest::SkillInspect {
                path: "/tmp/skill".into(),
            },
            ClientRequest::SkillInstall {
                path: "/tmp/skill".into(),
                expected: None,
                replace_signer: false,
            },
            ClientRequest::SkillList,
            ClientRequest::SkillVerify { name: None },
            ClientRequest::SkillRemove {
                name: "yapcad".into(),
                version: None,
            },
        ] {
            let (daemon, mut writer) = UnixStream::pair().unwrap();
            let mut reader = BufReader::new(daemon);
            let refused = reject_remote_request(&request, &mut reader, &mut writer).unwrap();
            assert!(
                matches!(&refused, Some(ServerResponse::Error { code, .. }) if code == "local_only"),
                "{request:?}: {refused:?}"
            );
        }
    }

    #[test]
    fn f26_a_request_must_be_finished_once_it_has_begun() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(server);

        // Two requests sent together are read one at a time.
        client.write_all(b"one\ntwo\n").unwrap();
        assert_eq!(read_bytes(&mut reader, None).unwrap().unwrap(), b"one\n");
        assert_eq!(read_bytes(&mut reader, None).unwrap().unwrap(), b"two\n");

        // An idle client is not on the clock: a request that begins later
        // than the request timeout is still read.
        let late = thread::spawn(move || {
            thread::sleep(Duration::from_millis(600));
            client.write_all(b"late\n").unwrap();
            client
        });
        assert_eq!(read_bytes(&mut reader, None).unwrap().unwrap(), b"late\n");
        let mut client = late.join().unwrap();

        // A request sent a byte at a time gets the whole timeout, not a new
        // one for every byte.
        let dripping = thread::spawn(move || {
            for _ in 0..40 {
                if client.write_all(b"x").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
        let started = Instant::now();
        let error = read_bytes(&mut reader, None).unwrap_err();
        assert!(
            error.to_string().contains("did not finish a request"),
            "{error:#}"
        );
        assert!(started.elapsed() < Duration::from_millis(1500));
        drop(reader);
        dripping.join().unwrap();
    }

    #[test]
    fn f26_a_new_connection_must_send_its_request_in_time() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(server);
        let started = Instant::now();
        let error = read_bytes(&mut reader, Some(Duration::from_millis(200))).unwrap_err();
        assert!(error.to_string().contains("sent no request"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(2));
        // A client that closes has sent nothing, which is not an error.
        drop(client);
        assert!(
            read_bytes(&mut reader, Some(Duration::from_millis(200)))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn f26_connections_are_limited_and_places_are_returned() {
        let connections = Arc::new(Connections::default());
        let mut descendants = (0..MAX_DESCENDANT_CONNECTIONS)
            .map(|_| connections.admit(true).unwrap())
            .collect::<Vec<_>>();
        // Descendants have a limit of their own, which leaves places for
        // the user's clients.
        assert!(connections.admit(true).is_none());
        let others = (MAX_DESCENDANT_CONNECTIONS..MAX_CONNECTIONS)
            .map(|_| connections.admit(false).unwrap())
            .collect::<Vec<_>>();
        assert!(connections.admit(false).is_none());
        descendants.pop();
        assert!(connections.admit(true).is_some());
        drop(others);
        drop(descendants);
        assert_eq!(*connections.served.lock_recover(), (0, 0));
    }

    #[test]
    fn f33_a_socket_is_claimed_by_one_daemon_at_a_time() {
        let temporary = tempfile::TempDir::new().unwrap();
        let directory = temporary.path().join("run");
        let socket = directory.join("xshelld.sock");
        let held = prepare_socket(&socket).unwrap();
        // A second daemon is refused before it probes or removes anything,
        // even though nothing is listening yet.
        let error = prepare_socket(&socket).unwrap_err();
        assert!(
            format!("{error:#}").contains("already serving"),
            "{error:#}"
        );
        // The lock goes with its holder; a later daemon can start.
        drop(held);
        prepare_socket(&socket).unwrap();
    }

    /// Both service managers return before they have finished acting, so a verb
    /// has to wait for the state it asked for rather than for any settled
    /// state. Observed on macOS 15: `launchctl bootout` returns while
    /// `launchctl print` still reports the old service as running, which made
    /// `service stop` print "running" immediately after stopping it.
    #[test]
    fn stop_waits_for_the_service_to_stop_not_merely_to_settle() {
        let running = ServiceState::Running { pid: Some(42) };

        assert!(
            !Expect::NotRunning.satisfied_by(&running),
            "a still-running service must not satisfy a stop"
        );
        // `Running` is a settled state, so a settle-only wait would have
        // returned it and reported the stop as a no-op.
        assert!(Expect::Settled.satisfied_by(&running));

        for stopped in [
            ServiceState::Stopped,
            ServiceState::Installed,
            ServiceState::NotInstalled,
        ] {
            assert!(Expect::NotRunning.satisfied_by(&stopped), "{stopped}");
        }
    }

    /// A daemon started by hand holds the state directory, and the service's
    /// own then exits at every start until systemd gives up on it.
    #[test]
    fn a_daemon_outside_the_service_is_told_from_the_services_own() {
        let temporary = tempfile::TempDir::new().unwrap();
        let socket = temporary.path().join("x.sock");
        let failed = ServiceState::Failed {
            detail: "boom".to_owned(),
        };
        let settling = |detail: &str| ServiceState::Starting {
            detail: detail.to_owned(),
        };
        assert_eq!(outside_daemon(&socket, &failed), None, "nobody serves it");

        let _listener = UnixListener::bind(&socket).unwrap();
        let own = std::process::id();
        for state in [
            ServiceState::Running { pid: Some(own) },
            ServiceState::Running { pid: None },
            settling("deactivating"),
        ] {
            assert_eq!(outside_daemon(&socket, &state), None, "{state}");
        }
        for state in [
            ServiceState::Running { pid: Some(own + 1) },
            settling("activating"),
            ServiceState::NotInstalled,
            ServiceState::Stopped,
            failed,
        ] {
            assert_eq!(outside_daemon(&socket, &state), Some(own), "{state}");
        }
    }

    #[test]
    fn stopping_an_outside_daemon_waits_until_it_is_gone() {
        let spawn = |script: &str| {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            // The script says when it is ready for the signal.
            let mut ready = [0; 1];
            child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
            child
        };
        let mut child = spawn("trap 'sleep 0.3; exit' TERM; echo; while :; do sleep 0.05; done");
        let pid = child.id();
        let reaper = thread::spawn(move || child.wait().unwrap());
        stop_outside_daemon(pid, Duration::from_secs(20)).unwrap();
        reaper.join().unwrap();

        let mut stubborn = spawn("trap '' TERM; echo; while :; do sleep 0.05; done");
        let error = stop_outside_daemon(stubborn.id(), Duration::from_millis(200)).unwrap_err();
        assert!(error.to_string().contains("still running"), "{error:#}");
        stubborn.kill().unwrap();
        stubborn.wait().unwrap();
    }

    #[test]
    fn start_waits_for_running_and_ignores_the_spawn_transition() {
        let spawning = ServiceState::Starting {
            detail: "xpcproxy".to_owned(),
        };
        assert!(!Expect::Running.satisfied_by(&spawning));
        assert!(!Expect::Settled.satisfied_by(&spawning));
        assert!(Expect::Running.satisfied_by(&ServiceState::Running { pid: Some(1) }));
        // A failed unit is settled; the caller reports it rather than spinning.
        assert!(Expect::Settled.satisfied_by(&ServiceState::Failed {
            detail: "boom".to_owned()
        }));
    }

    /// The unit must run the binary that installed it and pin the configuration
    /// the daemon would otherwise read from an environment a service does not
    /// inherit.
    #[test]
    fn service_definition_pins_this_binary_and_the_resolved_config() {
        let config = PathBuf::from("/etc/xshell/config.toml");
        let (definition, home) = service_definition(Some(&config)).unwrap();

        assert_eq!(definition.config.as_deref(), Some(config.as_path()));
        assert_eq!(definition.program, std::env::current_exe().unwrap());
        assert!(definition.program.is_absolute());
        assert!(definition.log_directory.starts_with(&home));

        let arguments = definition.program_arguments();
        assert_eq!(arguments[arguments.len() - 2], "--config");
        assert_eq!(arguments[arguments.len() - 1], config.display().to_string());

        let (bare, _) = service_definition(None).unwrap();
        assert_eq!(bare.program_arguments().len(), 1);
    }

    struct Named;

    #[async_trait::async_trait]
    impl xshell_execution::ToolProvider for Named {
        fn name(&self) -> &str {
            "memory"
        }

        fn tools(&self) -> Vec<xshell_execution::ProvidedTool> {
            ["memory_get", "memory_put"]
                .into_iter()
                .map(|name| xshell_execution::ProvidedTool {
                    definition: xshell_core::ToolDefinition {
                        name: name.into(),
                        description: "A memory tool.".into(),
                        parameters: serde_json::json!({"type": "object"}),
                    },
                    access: xshell_execution::ToolAccess::ReadOnly,
                    approval: xshell_execution::ToolApproval::NotRequired,
                })
                .collect()
        }

        async fn call(
            &self,
            _tool: &str,
            _context: xshell_execution::ToolContext,
        ) -> Result<String> {
            Ok(String::new())
        }
    }

    #[test]
    fn startup_names_the_provided_tools_and_their_identity() {
        assert_eq!(describe_tools(&ToolRegistry::empty()), "none");
        let registry = ToolRegistry::builder()
            .provider(Arc::new(Named))
            .build()
            .unwrap();
        let identity = registry.identity().unwrap();
        assert_eq!(
            describe_tools(&registry),
            format!("memory_get, memory_put ({})", &identity[..12])
        );
    }

    #[test]
    fn the_daemon_policy_carries_the_compiled_in_tools() {
        let registry = ToolRegistry::builder()
            .provider(Arc::new(Named))
            .build()
            .unwrap();
        let policy = daemon_policy(
            &SessionConfig::default(),
            xshell_execution::Policy::default(),
            Arc::clone(&registry),
            CredentialRoutes::default(),
            SessionConfig::default().blocked_paths(),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&policy.tools, &registry));
        assert!(Daemon::new().tools.is_empty());
    }
}
