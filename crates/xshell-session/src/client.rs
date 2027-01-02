use crate::{
    ApprovalReply, AttachmentRole, ClientRequest, DAEMON_PROBE_SCHEMA_VERSION, DaemonProbeReport,
    DaemonProbeStatus, EventBatch, ImageResource, ModelBinding, PtySize, PtyTicket,
    SESSION_PROTOCOL_VERSION, ServerResponse, SessionCreation, SessionDescriptor, SessionSnapshot,
    ShellCompletionResult, TurnInput, ViewResource,
};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use xshell_core::ChatMessage;
use xshell_execution::{ApprovalDecision, ApprovalPolicy};

const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a local daemon has to answer an open request.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Refuse a socket that another user's process is serving. The client sends
/// that process the control token and then everything the user types, so the
/// directory's permissions are not left as the only check (F26).
fn require_own_daemon(stream: &UnixStream, socket: &Path) -> Result<()> {
    let uid = xshell_platform::peer_uid(stream)
        .with_context(|| format!("cannot identify the service at {}", socket.display()))?;
    let own = xshell_platform::effective_uid();
    if uid != own {
        bail!(
            "the session service at {} is run by uid {uid}, not by this user (uid {own}); \
             refusing to connect to it",
            socket.display()
        );
    }
    Ok(())
}

/// Whether `error` is a socket read that ran out of time.
fn is_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        })
    })
}
/// A repair waits for the remote service manager to settle and for the daemon
/// to accept a connection, so it needs a longer bound than a read-only probe.
const REMOTE_REPAIR_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REMOTE_PROBE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionHandshake {
    Opened {
        protocol_version: u32,
        host_id: String,
        host_alias: String,
        user: String,
    },
    Rejected {
        code: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteDaemonProbe {
    MissingBinary,
    Report(DaemonProbeReport),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteBootstrapAction {
    Connect,
    Install,
    Upgrade {
        binary_version: String,
        supported_protocol_version: u32,
    },
    Start,
    Restart {
        reason: String,
    },
    Rejected {
        code: String,
        message: String,
    },
}

/// A bootstrap repair that needs no new bytes on the remote host.
///
/// `Start` and `Restart` act on an `xshelld` that is already installed and
/// already speaks this protocol, using the SSH authority the controller
/// exercises on every connect. They are therefore separable from `Install` and
/// `Upgrade`, which place and execute new binaries and wait on the deployment
/// authorization contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteRepair {
    Start,
    Restart,
}

impl RemoteRepair {
    /// The `xshelld service` verb that performs this repair.
    #[must_use]
    pub fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Restart => "restart",
        }
    }

    /// The remote argument vector, passed to `ssh` as separate arguments.
    ///
    /// Every element is a fixed string. Nothing derived from the destination,
    /// the probe response, or any other remote-controlled value reaches the
    /// command, so a hostile probe reply cannot extend what runs on the host.
    #[must_use]
    pub fn remote_command(self) -> [&'static str; 3] {
        ["xshelld", "service", self.verb()]
    }

    /// The repair a decision calls for, if it is one of the two that are in
    /// scope without an installation step.
    #[must_use]
    pub fn for_action(action: &RemoteBootstrapAction) -> Option<Self> {
        match action {
            RemoteBootstrapAction::Start => Some(Self::Start),
            RemoteBootstrapAction::Restart { .. } => Some(Self::Restart),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteTarget {
    Aarch64AppleDarwin,
    X86_64AppleDarwin,
    Aarch64UnknownLinuxMusl,
    X86_64UnknownLinuxMusl,
}

impl RemoteTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aarch64AppleDarwin => "aarch64-apple-darwin",
            Self::X86_64AppleDarwin => "x86_64-apple-darwin",
            Self::Aarch64UnknownLinuxMusl => "aarch64-unknown-linux-musl",
            Self::X86_64UnknownLinuxMusl => "x86_64-unknown-linux-musl",
        }
    }
}

impl RemoteDaemonProbe {
    pub fn required_action(&self) -> RemoteBootstrapAction {
        let Self::Report(report) = self else {
            return RemoteBootstrapAction::Install;
        };
        // The installed binary is usable when its range meets this build's.
        let remote_min = report
            .min_supported_protocol_version
            .unwrap_or(report.supported_protocol_version);
        if crate::negotiate_protocol(remote_min, report.supported_protocol_version).is_none() {
            return RemoteBootstrapAction::Upgrade {
                binary_version: report.binary_version.clone(),
                supported_protocol_version: report.supported_protocol_version,
            };
        }
        match &report.daemon {
            DaemonProbeStatus::Ready {
                protocol_version, ..
            } if crate::speaks_protocol(*protocol_version) => RemoteBootstrapAction::Connect,
            DaemonProbeStatus::Ready {
                protocol_version, ..
            } => RemoteBootstrapAction::Restart {
                reason: format!(
                    "running daemon speaks protocol {protocol_version}, but this xshell speaks {} to {SESSION_PROTOCOL_VERSION}",
                    crate::MIN_SESSION_PROTOCOL_VERSION
                ),
            },
            DaemonProbeStatus::Incompatible { message, .. } => RemoteBootstrapAction::Restart {
                reason: message.clone(),
            },
            DaemonProbeStatus::Unavailable { .. } => RemoteBootstrapAction::Start,
            DaemonProbeStatus::Rejected { code, message } => RemoteBootstrapAction::Rejected {
                code: code.clone(),
                message: message.clone(),
            },
        }
    }
}

/// The most turns a client keeps approval keys for. A session runs one turn
/// at a time, so this is far more than are ever live.
const MAX_APPROVAL_KEYS: usize = 64;

pub struct SessionClient {
    client_id: String,
    host_id: String,
    host_alias: String,
    user: String,
    /// The session protocol version agreed with the daemon.
    protocol_version: u32,
    /// Approval keys of turns this client submitted or was handed, newest
    /// last. They live only here, in memory.
    approval_keys: VecDeque<(String, String)>,
    reader: BufReader<Box<dyn Read + Send>>,
    writer: Box<dyn Write + Send>,
    _transport: TransportGuard,
}

enum TransportGuard {
    Local,
    Ssh(Child),
}

impl Drop for TransportGuard {
    fn drop(&mut self) {
        if let Self::Ssh(child) = self {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl SessionClient {
    /// Probe a local daemon without attaching to or mutating any session.
    /// Unlike `connect`, this preserves a protocol rejection as structured
    /// data so a bootstrap client can distinguish incompatibility from an
    /// unavailable service.
    pub fn probe(socket: &Path, client_version: &str) -> Result<SessionHandshake> {
        let stream = UnixStream::connect(socket).with_context(|| {
            format!(
                "cannot connect to xshell session service at {}",
                socket.display()
            )
        })?;
        require_own_daemon(&stream, socket)?;
        set_close_on_exec(&stream)?;
        stream
            .set_read_timeout(Some(PROBE_TIMEOUT))
            .context("cannot set session probe read timeout")?;
        stream
            .set_write_timeout(Some(PROBE_TIMEOUT))
            .context("cannot set session probe write timeout")?;
        let mut writer = stream.try_clone().context("cannot clone session socket")?;
        set_close_on_exec(&writer)?;
        serde_json::to_writer(&mut writer, &ClientRequest::open(client_version))?;
        writer.write_all(b"\n")?;
        writer.flush().context("cannot flush session probe")?;
        let mut reader = BufReader::new(stream);
        match receive_response(&mut reader)? {
            ServerResponse::Opened {
                protocol_version,
                host_id,
                host_alias,
                user,
                ..
            } => Ok(SessionHandshake::Opened {
                protocol_version,
                host_id,
                host_alias,
                user,
            }),
            ServerResponse::Error { code, message } => {
                Ok(SessionHandshake::Rejected { code, message })
            }
            response => bail!("unexpected session probe response: {response:?}"),
        }
    }

    /// Connect to the local daemon at `socket`, authenticating with the
    /// control token it keeps beside the socket (F27).
    pub fn connect(socket: &Path, client_version: &str) -> Result<Self> {
        Self::connect_within(socket, client_version, OPEN_TIMEOUT)
    }

    fn connect_within(socket: &Path, client_version: &str, open_timeout: Duration) -> Result<Self> {
        let stream = UnixStream::connect(socket).with_context(|| {
            format!(
                "cannot connect to xshell session service at {}",
                socket.display()
            )
        })?;
        require_own_daemon(&stream, socket)?;
        let token = crate::read_token(&crate::control_token_path(socket))?;
        set_close_on_exec(&stream)?;
        let writer = stream.try_clone().context("cannot clone session socket")?;
        set_close_on_exec(&writer)?;
        // The daemon answers an open request at once. Without a limit, a
        // process that holds the socket but never answers would hang the
        // client here (F26). Later requests have no limit: some wait on a
        // turn for as long as it runs.
        let timeouts = stream.try_clone().context("cannot clone session socket")?;
        timeouts
            .set_read_timeout(Some(open_timeout))
            .context("cannot set session open timeout")?;
        let opened = Self::open(
            Box::new(stream),
            Box::new(writer),
            TransportGuard::Local,
            client_version,
            Some(token),
        );
        let client = match opened {
            Err(error) if is_timeout(&error) => bail!(
                "the session service at {} did not answer within {:?}",
                socket.display(),
                open_timeout
            ),
            opened => opened?,
        };
        timeouts
            .set_read_timeout(None)
            .context("cannot clear session open timeout")?;
        Ok(client)
    }

    /// Discover an installed remote binary and its running daemon without
    /// attaching to or mutating a session. A missing `xshelld` is represented
    /// as data so the caller can offer an explicit bootstrap operation.
    pub fn probe_ssh(destination: &str) -> Result<RemoteDaemonProbe> {
        validate_ssh_destination(destination)?;
        let (status, bytes) = run_bounded_ssh(
            destination,
            &["xshelld", "probe"],
            MAX_REMOTE_PROBE_BYTES,
            REMOTE_PROBE_TIMEOUT,
            "xshelld probe",
        )?;
        parse_remote_probe(status, &bytes)
            .with_context(|| format!("invalid xshelld probe response from {destination:?}"))
    }

    /// Ask a remote host's service manager to start or restart its `xshelld`.
    ///
    /// This is the only remote-mutating operation the controller performs
    /// without an installation step, and it changes no bytes on that host: it
    /// runs an already-installed binary's own `service` subcommand, which waits
    /// for the daemon to accept a connection before reporting success.
    ///
    /// Callers must authorize this first. A restart in particular terminates
    /// work the remote daemon owns, including sessions belonging to other
    /// controllers attached to that host.
    pub fn repair_ssh(destination: &str, repair: RemoteRepair) -> Result<String> {
        validate_ssh_destination(destination)?;
        let (status, bytes) = run_bounded_ssh(
            destination,
            &repair.remote_command(),
            MAX_REMOTE_PROBE_BYTES,
            REMOTE_REPAIR_TIMEOUT,
            "service repair",
        )?;
        let output = String::from_utf8_lossy(&bytes).trim().to_owned();
        if !status.success() {
            bail!(
                "`xshelld service {}` on {destination:?} exited with {status}; an xshelld older \
                 than the service subcommand cannot be repaired remotely and needs its daemon \
                 started by hand{}{}",
                repair.verb(),
                if output.is_empty() { "" } else { ": " },
                output
            );
        }
        Ok(output)
    }

    /// Detect the release target for a remote macOS or Linux host without
    /// changing remote state or relying on shell startup files.
    pub fn detect_ssh_target(destination: &str) -> Result<RemoteTarget> {
        validate_ssh_destination(destination)?;
        let (status, bytes) = run_bounded_ssh(
            destination,
            &["uname", "-sm"],
            1024,
            REMOTE_PROBE_TIMEOUT,
            "platform probe",
        )?;
        if !status.success() {
            bail!("remote platform probe exited with {status}");
        }
        parse_remote_target(&bytes)
            .with_context(|| format!("unsupported platform reported by {destination:?}"))
    }

    pub fn connect_ssh(destination: &str, client_version: &str) -> Result<Self> {
        validate_ssh_destination(destination)?;
        let mut ssh = Command::new("ssh");
        ssh.args(["-T", "--", destination, "xshelld", "serve-stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        xshell_platform::descriptors::restrict_inherited_descriptors(&mut ssh);
        let mut child = ssh
            .spawn()
            .with_context(|| format!("cannot start ssh connection to {destination:?}"))?;
        let reader = child.stdout.take().context("cannot capture ssh stdout")?;
        let writer = child.stdin.take().context("cannot open ssh stdin")?;
        // The remote `serve-stdio` authenticates to its own daemon with that
        // host's token; SSH is this connection's authentication.
        Self::open(
            Box::new(reader),
            Box::new(writer),
            TransportGuard::Ssh(child),
            client_version,
            None,
        )
        .with_context(|| format!("cannot open xshell session service on {destination:?}"))
    }

    fn open(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        transport: TransportGuard,
        client_version: &str,
        token: Option<String>,
    ) -> Result<Self> {
        let mut client = Self {
            client_id: String::new(),
            host_id: String::new(),
            host_alias: String::new(),
            user: String::new(),
            protocol_version: SESSION_PROTOCOL_VERSION,
            approval_keys: VecDeque::new(),
            reader: BufReader::new(reader),
            writer,
            _transport: transport,
        };
        client.send(&match token {
            Some(token) => ClientRequest::open_with_token(client_version, token),
            None => ClientRequest::open(client_version),
        })?;
        match client.receive()? {
            ServerResponse::Opened {
                protocol_version,
                client_id,
                host_id,
                host_alias,
                user,
            } => {
                if !crate::speaks_protocol(protocol_version) {
                    bail!(
                        "session service chose protocol {protocol_version} but this client speaks {} to {SESSION_PROTOCOL_VERSION}; \
                         the running xshelld and this xshell are builds too far apart — upgrade the older of the two",
                        crate::MIN_SESSION_PROTOCOL_VERSION
                    );
                }
                client.protocol_version = protocol_version;
                client.client_id = client_id;
                client.host_id = host_id;
                client.host_alias = host_alias;
                client.user = user;
                Ok(client)
            }
            response => response_error("open", response),
        }
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// The session protocol version agreed with the daemon: the newest both
    /// speak.
    pub fn protocol_version(&self) -> u32 {
        self.protocol_version
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn host_alias(&self) -> &str {
        &self.host_alias
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn list(&mut self) -> Result<Vec<SessionDescriptor>> {
        self.send(&ClientRequest::List)?;
        match self.receive()? {
            ServerResponse::Catalog { sessions } => Ok(sessions),
            response => response_error("list", response),
        }
    }

    pub fn create(&mut self, session: SessionCreation) -> Result<SessionSnapshot> {
        self.send(&ClientRequest::Create { session })?;
        match self.receive()? {
            ServerResponse::Created { session } => Ok(session),
            response => response_error("create", response),
        }
    }

    pub fn attach(&mut self, selector: String) -> Result<SessionSnapshot> {
        self.send(&ClientRequest::Attach {
            selector,
            role: AttachmentRole::Owner,
        })?;
        match self.receive()? {
            ServerResponse::Attached { session, .. } => Ok(session),
            response => response_error("attach", response),
        }
    }

    pub fn switch(&mut self, selector: String) -> Result<SessionSnapshot> {
        self.send(&ClientRequest::Switch {
            selector,
            role: AttachmentRole::Owner,
        })?;
        match self.receive()? {
            ServerResponse::Attached { session, .. } => Ok(session),
            response => response_error("switch", response),
        }
    }

    pub fn update(
        &mut self,
        session_id: String,
        model: ModelBinding,
        cwd: PathBuf,
        history: Vec<ChatMessage>,
    ) -> Result<SessionDescriptor> {
        self.send(&ClientRequest::Update {
            session_id,
            model,
            cwd,
            history,
        })?;
        match self.receive()? {
            ServerResponse::Updated { session } => Ok(session),
            response => response_error("update", response),
        }
    }

    pub fn snapshot(&mut self, session_id: String) -> Result<SessionSnapshot> {
        self.send(&ClientRequest::Snapshot { session_id })?;
        match self.receive()? {
            ServerResponse::Snapshot { session } => Ok(session),
            response => response_error("snapshot", response),
        }
    }

    pub fn submit(
        &mut self,
        session_id: String,
        input: TurnInput,
        approval: ApprovalPolicy,
    ) -> Result<String> {
        self.submit_with_limits(session_id, input, approval, None, None)
    }

    /// Submit a turn asking for `limits`, which the daemon clamps to its
    /// `max_limits` (`None` asks for the built-in default profile), with an
    /// optional approval policy that can only restrict the daemon's.
    pub fn submit_with_limits(
        &mut self,
        session_id: String,
        input: TurnInput,
        approval: ApprovalPolicy,
        limits: Option<xshell_execution::TurnLimits>,
        policy: Option<xshell_execution::PolicyConfig>,
    ) -> Result<String> {
        self.send(&ClientRequest::Submit {
            session_id,
            input,
            approval,
            limits,
            policy,
        })?;
        match self.receive()? {
            ServerResponse::Accepted {
                turn_id,
                approval_key,
            } => {
                self.set_approval_key(turn_id.clone(), approval_key);
                Ok(turn_id)
            }
            response => response_error("submit", response),
        }
    }

    /// Upload an image file for the session's next agent message. The daemon
    /// decodes, bounds and re-encodes it, stores it in the session's store,
    /// and returns its reference to attach with
    /// [`TurnInput::Agent`]'s `images`.
    pub fn upload_image(
        &mut self,
        session_id: String,
        bytes: &[u8],
        label: String,
    ) -> Result<xshell_core::ImageRef> {
        use base64::Engine as _;
        if bytes.len() as u64 > crate::MAX_UPLOAD_IMAGE_BYTES {
            bail!(
                "the image is {} bytes; the limit is {}",
                bytes.len(),
                crate::MAX_UPLOAD_IMAGE_BYTES
            );
        }
        self.send(&ClientRequest::UploadImage {
            session_id,
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
            label,
        })?;
        match self.receive()? {
            ServerResponse::ImageStored { image } => Ok(image),
            response => response_error("image upload", response),
        }
    }

    /// Attach the image file at `path` on the session host. A relative
    /// `path` is taken from the session's working directory.
    pub fn attach_image(
        &mut self,
        session_id: String,
        path: PathBuf,
    ) -> Result<xshell_core::ImageRef> {
        self.send(&ClientRequest::AttachImage { session_id, path })?;
        match self.receive()? {
            ServerResponse::ImageStored { image } => Ok(image),
            response => response_error("image attach", response),
        }
    }

    /// Read the image file at `path` on the session host.
    pub fn view_image(&mut self, session_id: String, path: PathBuf) -> Result<ImageResource> {
        self.send(&ClientRequest::ViewImage { session_id, path })?;
        match self.receive()? {
            ServerResponse::ViewImage { resource } => Ok(resource),
            response => response_error("view image", response),
        }
    }

    pub fn events(
        &mut self,
        session_id: String,
        after_sequence: u64,
        wait_ms: u64,
    ) -> Result<EventBatch> {
        self.send(&ClientRequest::Events {
            session_id,
            after_sequence,
            wait_ms,
        })?;
        match self.receive()? {
            ServerResponse::Events { batch } => Ok(batch),
            response => response_error("events", response),
        }
    }

    /// Answer a waiting call. The turn's approval key is sent when this
    /// client holds it. Without it the daemon accepts a denial but not an
    /// approval, and the error is then [`crate::ApprovalUnauthorized`]; the
    /// call is still waiting.
    pub fn approve(
        &mut self,
        session_id: String,
        turn_id: String,
        call_id: String,
        decision: ApprovalDecision,
        source: xshell_execution::ApprovalSource,
    ) -> Result<()> {
        let approval_key = self.approval_key(&turn_id).map(str::to_owned);
        self.send(&ClientRequest::Approve {
            session_id,
            reply: ApprovalReply {
                turn_id,
                call_id,
                decision,
                source: Some(source),
            },
            approval_key,
        })?;
        match self.receive()? {
            ServerResponse::ApprovalAccepted => Ok(()),
            ServerResponse::Error { code, .. } if code == "approval_unauthorized" => {
                Err(crate::ApprovalUnauthorized.into())
            }
            response => response_error("approval", response),
        }
    }

    /// The approval key of `turn_id`, if this client submitted the turn or
    /// was handed its key.
    pub fn approval_key(&self, turn_id: &str) -> Option<&str> {
        self.approval_keys
            .iter()
            .rev()
            .find(|(turn, _)| turn == turn_id)
            .map(|(_, key)| key.as_str())
    }

    /// Hand this client the approval key of a turn another process
    /// submitted, so that it can approve that turn's calls.
    pub fn set_approval_key(&mut self, turn_id: String, approval_key: String) {
        self.approval_keys.retain(|(turn, _)| *turn != turn_id);
        if self.approval_keys.len() == MAX_APPROVAL_KEYS {
            self.approval_keys.pop_front();
        }
        self.approval_keys.push_back((turn_id, approval_key));
    }

    /// Where `turn_id` is: the session running it, and its durable record
    /// once it has finished. Fails for a turn the daemon does not know.
    pub fn locate_turn(&mut self, turn_id: String) -> Result<crate::TurnLocation> {
        self.send(&ClientRequest::LocateTurn { turn_id })?;
        match self.receive()? {
            ServerResponse::TurnLocated { location } => Ok(location),
            response => response_error("turn lookup", response),
        }
    }

    /// What installing the skill in `path` (absolute, on the session host)
    /// would do. Local only, like every skill request.
    pub fn skill_inspect(&mut self, path: PathBuf) -> Result<xshell_skills::Candidate> {
        self.send(&ClientRequest::SkillInspect { path })?;
        match self.receive()? {
            ServerResponse::SkillCandidate { candidate } => Ok(candidate),
            response => response_error("skill inspection", response),
        }
    }

    pub fn skill_install(
        &mut self,
        path: PathBuf,
        expected: Option<String>,
        replace_signer: bool,
    ) -> Result<xshell_skills::SkillSummary> {
        self.send(&ClientRequest::SkillInstall {
            path,
            expected,
            replace_signer,
        })?;
        match self.receive()? {
            ServerResponse::SkillInstalled { skill } => Ok(skill),
            response => response_error("skill installation", response),
        }
    }

    pub fn skill_list(&mut self) -> Result<Vec<xshell_skills::Listed>> {
        self.send(&ClientRequest::SkillList)?;
        match self.receive()? {
            ServerResponse::SkillList { skills } => Ok(skills),
            response => response_error("skill list", response),
        }
    }

    pub fn skill_verify(&mut self, name: Option<String>) -> Result<Vec<xshell_skills::Checked>> {
        self.send(&ClientRequest::SkillVerify { name })?;
        match self.receive()? {
            ServerResponse::SkillVerified { skills } => Ok(skills),
            response => response_error("skill verification", response),
        }
    }

    /// Remove a skill, or one version of it. Returns the versions removed.
    pub fn skill_remove(&mut self, name: String, version: Option<String>) -> Result<Vec<String>> {
        self.send(&ClientRequest::SkillRemove { name, version })?;
        match self.receive()? {
            ServerResponse::SkillRemoved { removed, .. } => Ok(removed),
            response => response_error("skill removal", response),
        }
    }

    /// Hand `message` to the running turn `turn_id` (docs/steering.md). Sends
    /// the turn's approval key, which only the client that submitted it
    /// holds. Fails, and nothing reaches the turn, when the daemon is too
    /// old, the turn has ended, or its model does not take messages mid-turn.
    pub fn steer(&mut self, session_id: String, turn_id: String, message: String) -> Result<()> {
        let approval_key = self.approval_key(&turn_id).map(str::to_owned);
        self.send(&ClientRequest::Steer {
            session_id,
            turn_id,
            message,
            approval_key,
        })?;
        match self.receive()? {
            ServerResponse::SteeringAccepted => Ok(()),
            response => response_error("steering", response),
        }
    }

    pub fn cancel(&mut self, session_id: String, turn_id: String) -> Result<()> {
        self.send(&ClientRequest::Cancel {
            session_id,
            turn_id,
        })?;
        match self.receive()? {
            ServerResponse::CancellationAccepted => Ok(()),
            response => response_error("cancel", response),
        }
    }

    pub fn complete_shell(
        &mut self,
        session_id: String,
        line: String,
        cursor: usize,
    ) -> Result<ShellCompletionResult> {
        self.send(&ClientRequest::CompleteShell {
            session_id,
            line,
            cursor,
        })?;
        match self.receive()? {
            ServerResponse::ShellCompletions { result } => Ok(result),
            response => response_error("shell completion", response),
        }
    }

    pub fn view_source(&mut self, session_id: String, path: PathBuf) -> Result<ViewResource> {
        self.send(&ClientRequest::ViewSource { session_id, path })?;
        match self.receive()? {
            ServerResponse::ViewSource { resource } => Ok(resource),
            response => response_error("view source", response),
        }
    }

    pub fn pty_start(
        &mut self,
        session_id: String,
        command: String,
        size: PtySize,
        terminal_type: Option<String>,
    ) -> Result<PtyTicket> {
        self.send(&ClientRequest::PtyStart {
            session_id,
            command,
            size,
            terminal_type,
        })?;
        match self.receive()? {
            ServerResponse::PtyStarted { ticket } => Ok(ticket),
            response => response_error("PTY start", response),
        }
    }

    pub fn pty_attach(
        &mut self,
        session_id: String,
        after_offset: Option<u64>,
    ) -> Result<PtyTicket> {
        self.send(&ClientRequest::PtyAttach {
            session_id,
            after_offset,
        })?;
        match self.receive()? {
            ServerResponse::PtyAttached { ticket } => Ok(ticket),
            response => response_error("PTY attach", response),
        }
    }

    pub fn pty_close(&mut self, session_id: String) -> Result<()> {
        self.send(&ClientRequest::PtyClose { session_id })?;
        match self.receive()? {
            ServerResponse::PtyClosed => Ok(()),
            response => response_error("PTY close", response),
        }
    }

    pub fn detach(&mut self) -> Result<Option<String>> {
        self.send(&ClientRequest::Detach)?;
        match self.receive()? {
            ServerResponse::Detached { session_id } => Ok(session_id),
            response => response_error("detach", response),
        }
    }

    pub fn rename(&mut self, session_id: String, name: String) -> Result<SessionDescriptor> {
        self.send(&ClientRequest::Rename { session_id, name })?;
        match self.receive()? {
            ServerResponse::Updated { session } => Ok(session),
            response => response_error("rename", response),
        }
    }

    pub fn close(&mut self, selector: Option<String>) -> Result<String> {
        self.send(&ClientRequest::Close { selector })?;
        match self.receive()? {
            ServerResponse::Closed { session_id } => Ok(session_id),
            response => response_error("close", response),
        }
    }

    fn send(&mut self, request: &ClientRequest) -> Result<()> {
        check_request_protocol(
            request.since_protocol(),
            self.protocol_version,
            &self.host_alias,
        )?;
        serde_json::to_writer(&mut self.writer, request)?;
        self.writer.write_all(b"\n")?;
        self.writer.flush().context("cannot flush session request")
    }

    fn receive(&mut self) -> Result<ServerResponse> {
        let response = receive_response(&mut self.reader)?;
        // Before the handshake there is no host to compare with.
        if !self.host_id.is_empty() {
            check_host(&response, &self.host_id)?;
        }
        Ok(response)
    }
}

/// The longest name a daemon may report for its host or its user.
const MAX_REMOTE_LABEL_BYTES: usize = 255;
/// The longest identifier a daemon may report.
const MAX_REMOTE_ID_BYTES: usize = 128;
/// The longest string a daemon may report in a model binding.
const MAX_REMOTE_MODEL_BYTES: usize = 2048;

/// Check what a daemon reports about itself and its sessions before any of
/// it is used or shown (F22).
///
/// The daemon checks these values too, but a client cannot rely on that: the
/// daemon may be another host's, and a hostile one would send a name holding
/// terminal control sequences. Names and identifiers that break the rules the
/// daemon itself applies make the whole response an error. Error text, which
/// has no fixed form, has what could change the terminal removed instead.
fn check_response(response: ServerResponse) -> Result<ServerResponse> {
    match response {
        ServerResponse::Opened {
            ref client_id,
            ref host_id,
            ref host_alias,
            ref user,
            ..
        } => {
            check_identifier("client ID", client_id)?;
            check_identifier("host ID", host_id)?;
            check_host_alias(host_alias)?;
            check_label("user name", user)?;
        }
        ServerResponse::Catalog { ref sessions } => {
            for session in sessions {
                check_descriptor(session)?;
            }
        }
        ServerResponse::Created { ref session }
        | ServerResponse::Attached { ref session, .. }
        | ServerResponse::Snapshot { ref session } => check_descriptor(&session.descriptor)?,
        ServerResponse::Updated { ref session } => check_descriptor(session)?,
        ServerResponse::Error { code, message } => {
            return Ok(ServerResponse::Error {
                code: xshell_core::text::escape_for_prompt(&code),
                message: xshell_core::text::strip_terminal_controls(&message),
            });
        }
        _ => {}
    }
    Ok(response)
}

/// Refuse a session a daemon reports for a host other than its own. Sessions
/// are addressed by host, so a daemon naming another host's ID could stand in
/// for that host's sessions.
fn check_host(response: &ServerResponse, host_id: &str) -> Result<()> {
    let same_host = |session: &SessionDescriptor| session.host_id == host_id;
    let consistent = match response {
        ServerResponse::Catalog { sessions } => sessions.iter().all(same_host),
        ServerResponse::Created { session }
        | ServerResponse::Attached { session, .. }
        | ServerResponse::Snapshot { session } => same_host(&session.descriptor),
        ServerResponse::Updated { session } => same_host(session),
        _ => true,
    };
    if !consistent {
        bail!("session service reported a session that belongs to another host");
    }
    Ok(())
}

fn check_descriptor(session: &SessionDescriptor) -> Result<()> {
    check_identifier("session ID", &session.id)?;
    check_identifier("host ID", &session.host_id)?;
    if crate::registry::validate_name(&session.name).is_err() {
        bail!("session service reported a session name that is not valid");
    }
    check_host_alias(&session.host_alias)?;
    check_label("user name", &session.user)?;
    let model = &session.model;
    for (what, value) in [
        ("model profile name", model.profile_name.as_deref()),
        ("model provider", Some(model.provider.as_str())),
        ("model name", Some(model.model.as_str())),
        ("model base URL", Some(model.base_url.as_str())),
        ("model key variable", model.api_key_env.as_deref()),
    ] {
        // These may be empty; they may not hold anything hidden.
        if let Some(value) = value
            && !value.is_empty()
            && !xshell_core::text::is_plain_label(value, MAX_REMOTE_MODEL_BYTES)
        {
            bail!("session service reported a {what} that is not valid");
        }
    }
    Ok(())
}

/// An identifier the daemon generates: ASCII letters, digits, `-` and `_`.
fn check_identifier(what: &str, value: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value.len() <= MAX_REMOTE_ID_BYTES
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    if !valid {
        bail!("session service reported a {what} that is not valid");
    }
    Ok(())
}

/// The daemon's own rule for a host alias, plus no invisible characters.
fn check_host_alias(value: &str) -> Result<()> {
    if value.contains([':', '/', '#']) {
        bail!("session service reported a host alias that is not valid");
    }
    check_label("host alias", value)
}

fn check_label(what: &str, value: &str) -> Result<()> {
    if !xshell_core::text::is_plain_label(value, MAX_REMOTE_LABEL_BYTES) {
        bail!("session service reported a {what} that is not valid");
    }
    Ok(())
}

/// Refuse a request that needs session protocol `needed` when the daemon
/// agreed to `agreed`. Sending it would get an error at best; at worst an
/// older daemon would read the part it knows and ignore the rest.
pub(crate) fn check_request_protocol(needed: u32, agreed: u32, host_alias: &str) -> Result<()> {
    if needed > agreed {
        bail!(
            "this needs session protocol {needed}, but xshelld on {host_alias} speaks {agreed}; \
             upgrade and restart xshelld there"
        );
    }
    Ok(())
}

fn validate_ssh_destination(destination: &str) -> Result<()> {
    if destination.trim().is_empty() || destination.starts_with('-') {
        bail!("SSH destination must be non-empty and may not begin with '-'");
    }
    Ok(())
}

fn run_bounded_ssh(
    destination: &str,
    remote_command: &[&str],
    maximum_bytes: usize,
    timeout: Duration,
    operation: &str,
) -> Result<(ExitStatus, Vec<u8>)> {
    let mut ssh = Command::new("ssh");
    ssh.args(["-T", "--", destination])
        .args(remote_command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    xshell_platform::descriptors::restrict_inherited_descriptors(&mut ssh);
    let mut child = ssh
        .spawn()
        .with_context(|| format!("cannot start SSH {operation} for {destination:?}"))?;
    let stdout = child
        .stdout
        .take()
        .with_context(|| format!("cannot capture SSH {operation} stdout"))?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take((maximum_bytes + 1) as u64)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("cannot poll SSH {operation}"))?
        {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            bail!("SSH {operation} for {destination:?} timed out");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("SSH {operation} output reader panicked"))??;
    if bytes.len() > maximum_bytes {
        bail!("SSH {operation} response exceeds {maximum_bytes} bytes");
    }
    Ok((status, bytes))
}

fn parse_remote_target(bytes: &[u8]) -> Result<RemoteTarget> {
    let output = std::str::from_utf8(bytes).context("platform probe returned non-UTF-8 output")?;
    let fields = output.split_whitespace().collect::<Vec<_>>();
    let [system, architecture] = fields.as_slice() else {
        bail!("expected `uname -sm` to return an operating system and architecture");
    };
    match (*system, *architecture) {
        ("Darwin", "arm64" | "aarch64") => Ok(RemoteTarget::Aarch64AppleDarwin),
        ("Darwin", "x86_64" | "amd64") => Ok(RemoteTarget::X86_64AppleDarwin),
        ("Linux", "arm64" | "aarch64") => Ok(RemoteTarget::Aarch64UnknownLinuxMusl),
        ("Linux", "x86_64" | "amd64") => Ok(RemoteTarget::X86_64UnknownLinuxMusl),
        _ => bail!("unsupported remote platform {system} {architecture}"),
    }
}

fn parse_remote_probe(status: ExitStatus, bytes: &[u8]) -> Result<RemoteDaemonProbe> {
    if bytes.len() > MAX_REMOTE_PROBE_BYTES {
        bail!("remote probe response exceeds {MAX_REMOTE_PROBE_BYTES} bytes");
    }
    if !status.success() {
        if status.code() == Some(127) && bytes.is_empty() {
            return Ok(RemoteDaemonProbe::MissingBinary);
        }
        bail!("remote probe exited with {status}");
    }
    let report: DaemonProbeReport = serde_json::from_slice(bytes)
        .context("remote probe did not return its JSON capability report")?;
    if report.schema_version != DAEMON_PROBE_SCHEMA_VERSION {
        bail!(
            "remote probe uses schema {}, but this client requires {}",
            report.schema_version,
            DAEMON_PROBE_SCHEMA_VERSION
        );
    }
    Ok(RemoteDaemonProbe::Report(report))
}

fn receive_response(reader: &mut dyn BufRead) -> Result<ServerResponse> {
    let mut bytes = Vec::new();
    let mut limited = reader.take((MAX_RESPONSE_BYTES + 1) as u64);
    let count = limited.read_until(b'\n', &mut bytes)?;
    if count == 0 {
        bail!("session service closed the connection");
    }
    if bytes.len() > MAX_RESPONSE_BYTES || bytes.last() != Some(&b'\n') {
        bail!("session service response exceeds {MAX_RESPONSE_BYTES} bytes");
    }
    let response =
        serde_json::from_slice(&bytes).context("session service returned an invalid response")?;
    check_response(response)
}

fn response_error<T>(operation: &str, response: ServerResponse) -> Result<T> {
    match response {
        ServerResponse::Error { code, message } => {
            bail!("session {operation} failed ({code}): {message}")
        }
        response => bail!("unexpected session {operation} response: {response:?}"),
    }
}

fn set_close_on_exec(stream: &UnixStream) -> Result<()> {
    let descriptor = stream.as_raw_fd();
    // SAFETY: fcntl(2) with these commands takes only integers and has no memory-safety
    // preconditions.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error()).context("cannot inspect session socket flags");
    }
    // SAFETY: fcntl(2) with these commands takes only integers and has no memory-safety
    // preconditions.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error())
            .context("cannot protect session socket from child processes");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn f26_a_service_that_never_answers_does_not_hang_the_client() {
        let temporary = tempfile::TempDir::new().unwrap();
        let socket = temporary.path().join("xshelld.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        crate::write_new_token(&crate::control_token_path(&socket)).unwrap();
        // Accepts the connection and holds it without answering.
        let held = std::thread::spawn(move || listener.accept().unwrap().0);
        let started = std::time::Instant::now();
        let error = SessionClient::connect_within(&socket, "test", Duration::from_millis(300))
            .err()
            .expect("an unanswered open succeeded");
        assert!(error.to_string().contains("did not answer"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(held.join().unwrap());
    }

    fn read(json: &serde_json::Value) -> Result<ServerResponse> {
        let mut bytes = serde_json::to_vec(json).unwrap();
        bytes.push(b'\n');
        receive_response(&mut bytes.as_slice())
    }

    fn opened() -> serde_json::Value {
        serde_json::json!({
            "response": "opened",
            "protocol_version": SESSION_PROTOCOL_VERSION,
            "client_id": "0a4d8c58-5f43-4b77-9b0d-3c8a2f1e6d70",
            "host_id": "7f0b2a9e-1c3d-4e5f-8a6b-9c0d1e2f3a4b",
            "host_alias": "build-host",
            "user": "dev",
        })
    }

    fn descriptor() -> serde_json::Value {
        serde_json::json!({
            "id": "5e1f0c2a-7b3d-4a6e-9c8b-1d2e3f4a5b6c",
            "name": "main",
            "host_id": "7f0b2a9e-1c3d-4e5f-8a6b-9c0d1e2f3a4b",
            "host_alias": "build-host",
            "user": "dev",
            "model": {
                "profile_name": "default",
                "provider": "anthropic",
                "model": "claude-opus-5-5",
                "base_url": "https://api.anthropic.com",
                "api_key_env": "ANTHROPIC_API_KEY",
            },
            "cwd": "/srv/project",
            "persistence": "durable",
            "visibility": "host_only",
            "access_mode": "single_user",
            "status": "detached",
            "activity": {"kind": "idle"},
            "attached_clients": 0,
            "created_at_unix_ms": 1,
            "last_active_at_unix_ms": 1,
        })
    }

    #[test]
    fn f22_a_response_with_valid_names_is_accepted_unchanged() {
        assert!(matches!(read(&opened()), Ok(ServerResponse::Opened { .. })));
        let catalog = serde_json::json!({"response": "catalog", "sessions": [descriptor()]});
        let Ok(ServerResponse::Catalog { sessions }) = read(&catalog) else {
            panic!("a valid catalog was refused");
        };
        assert_eq!(sessions[0].name, "main");
        assert_eq!(sessions[0].host_alias, "build-host");
        assert_eq!(sessions[0].model.model, "claude-opus-5-5");
    }

    #[test]
    fn f22_a_name_a_daemon_reports_cannot_hold_control_or_hidden_text() {
        let hostile = [
            "x\u{1b}]52;c;Zm9v\u{7}",
            "x\u{1b}[2J",
            "x\ny",
            "x\u{202e}y",
            "x\u{200b}y",
            "",
        ];
        for value in hostile {
            for field in ["client_id", "host_id", "host_alias", "user"] {
                let mut response = opened();
                response[field] = value.into();
                let error = read(&response).expect_err(field).to_string();
                assert!(!error.contains(['\u{1b}', '\u{202e}', '\n']), "{error:?}");
            }
            for field in ["id", "name", "host_id", "host_alias", "user"] {
                let mut session = descriptor();
                session[field] = value.into();
                for response in [
                    serde_json::json!({"response": "catalog", "sessions": [session.clone()]}),
                    serde_json::json!({"response": "updated", "session": session.clone()}),
                    serde_json::json!({
                        "response": "snapshot",
                        "session": {"descriptor": session.clone(), "history": []},
                    }),
                ] {
                    assert!(read(&response).is_err(), "{field} {value:?}");
                }
            }
            if value.is_empty() {
                // A model binding may leave a field empty.
                continue;
            }
            for field in [
                "profile_name",
                "provider",
                "model",
                "base_url",
                "api_key_env",
            ] {
                let mut session = descriptor();
                session["model"][field] = value.into();
                let response = serde_json::json!({"response": "catalog", "sessions": [session]});
                assert!(read(&response).is_err(), "model {field} {value:?}");
            }
        }
        // The daemon's own rules for a session name and a host alias.
        let mut session = descriptor();
        session["name"] = "other:main".into();
        assert!(read(&serde_json::json!({"response": "updated", "session": session})).is_err());
        let mut response = opened();
        response["host_alias"] = "host/other".into();
        assert!(read(&response).is_err());
    }

    #[test]
    fn f22_error_text_from_a_daemon_loses_what_could_change_the_terminal() {
        let response = serde_json::json!({
            "response": "error",
            "code": "bad\u{1b}[2Jcode",
            "message": "no such session\u{1b}]52;c;Zm9v\u{7}\u{202e}\nsecond line",
        });
        let Ok(ServerResponse::Error { code, message }) = read(&response) else {
            panic!("an error response was refused");
        };
        assert_eq!(code, "bad\\u{1b}[2Jcode");
        assert_eq!(message, "no such session]52;c;Zm9v\nsecond line");
    }

    #[test]
    fn f22_a_session_reported_for_another_host_is_refused() {
        let catalog = serde_json::json!({"response": "catalog", "sessions": [descriptor()]});
        let response = read(&catalog).unwrap();
        assert!(check_host(&response, "7f0b2a9e-1c3d-4e5f-8a6b-9c0d1e2f3a4b").is_ok());
        assert!(check_host(&response, "00000000-0000-4000-8000-000000000000").is_err());
        let snapshot = serde_json::json!({
            "response": "attached",
            "role": "owner",
            "session": {"descriptor": descriptor(), "history": []},
        });
        let response = read(&snapshot).unwrap();
        assert!(check_host(&response, "00000000-0000-4000-8000-000000000000").is_err());
        assert!(check_host(&read(&opened()).unwrap(), "anything").is_ok());
    }

    fn report(protocol: u32, daemon: DaemonProbeStatus) -> RemoteDaemonProbe {
        ranged_report(None, protocol, daemon)
    }

    /// A report from a binary that speaks `min..=protocol`, or only
    /// `protocol` when `min` is `None`.
    fn ranged_report(
        min: Option<u32>,
        protocol: u32,
        daemon: DaemonProbeStatus,
    ) -> RemoteDaemonProbe {
        RemoteDaemonProbe::Report(DaemonProbeReport {
            schema_version: DAEMON_PROBE_SCHEMA_VERSION,
            binary_version: "0.2.0".into(),
            supported_protocol_version: protocol,
            min_supported_protocol_version: min,
            daemon,
        })
    }

    #[test]
    fn a_remote_binary_is_usable_when_its_protocol_range_meets_ours() {
        use crate::MIN_SESSION_PROTOCOL_VERSION as OLDEST;
        const NEWEST: u32 = SESSION_PROTOCOL_VERSION;
        let stopped = || DaemonProbeStatus::Unavailable {
            message: "not running".into(),
        };
        let usable = |min, max| match ranged_report(min, max, stopped()).required_action() {
            RemoteBootstrapAction::Start => true,
            RemoteBootstrapAction::Upgrade { .. } => false,
            other => panic!("unexpected action {other:?}"),
        };
        // An older binary this build still speaks to, and a newer one that
        // still speaks to this build.
        assert!(usable(None, OLDEST));
        assert!(usable(Some(1), OLDEST));
        assert!(usable(Some(NEWEST), NEWEST + 5));
        assert!(usable(Some(OLDEST), NEWEST));
        // Too old, and too new.
        assert!(!usable(None, OLDEST - 1));
        assert!(!usable(Some(1), OLDEST - 1));
        assert!(!usable(Some(NEWEST + 1), NEWEST + 5));
        assert!(!usable(None, NEWEST + 1));

        // A running daemon is connected to when it speaks a version this
        // build does, and restarted otherwise.
        let running = |protocol_version| {
            ranged_report(
                Some(1),
                NEWEST,
                DaemonProbeStatus::Ready {
                    protocol_version,
                    host_id: "host-id".into(),
                    host_alias: "host".into(),
                    user: "user".into(),
                },
            )
            .required_action()
        };
        assert_eq!(running(OLDEST), RemoteBootstrapAction::Connect);
        assert_eq!(running(NEWEST), RemoteBootstrapAction::Connect);
        assert!(matches!(
            running(OLDEST - 1),
            RemoteBootstrapAction::Restart { .. }
        ));
    }

    #[test]
    fn a_request_newer_than_the_agreed_protocol_is_not_sent() {
        assert!(check_request_protocol(37, 37, "build-host").is_ok());
        assert!(check_request_protocol(36, 37, "build-host").is_ok());
        let error = check_request_protocol(38, 37, "build-host")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("needs session protocol 38")
                && error.contains("xshelld on build-host speaks 37"),
            "{error}"
        );
        // Every request this build has is one its oldest peer serves.
        assert!(ClientRequest::List.since_protocol() <= crate::MIN_SESSION_PROTOCOL_VERSION);
        // Renaming is sent only to a daemon that knows it.
        let rename = ClientRequest::Rename {
            session_id: "s".into(),
            name: "n".into(),
        };
        assert_eq!(rename.since_protocol(), crate::RENAME_PROTOCOL_VERSION);
        assert!(check_request_protocol(rename.since_protocol(), 43, "old-host").is_err());
        assert!(check_request_protocol(rename.since_protocol(), 44, "new-host").is_ok());
        // Steering too: an older daemon gets no such request, and the
        // client queues the message instead.
        let steer = ClientRequest::Steer {
            session_id: "s".into(),
            turn_id: "t".into(),
            message: "m".into(),
            approval_key: None,
        };
        assert_eq!(steer.since_protocol(), crate::STEER_PROTOCOL_VERSION);
        assert!(check_request_protocol(steer.since_protocol(), 46, "old-host").is_err());
        assert!(
            check_request_protocol(steer.since_protocol(), crate::STEER_PROTOCOL_VERSION, "new")
                .is_ok()
        );
        // A policy with an `always_ask` list is sent only to a daemon that
        // knows the list; one without goes to any.
        let submit = |policy: xshell_execution::PolicyConfig| ClientRequest::Submit {
            session_id: "s".into(),
            input: crate::TurnInput::Agent {
                message: "m".into(),
                images: Vec::new(),
            },
            approval: xshell_execution::ApprovalPolicy::Auto,
            limits: None,
            policy: Some(policy),
        };
        let asking = submit(xshell_execution::PolicyConfig {
            always_ask: vec!["run_shell: git push *".into()],
            ..Default::default()
        });
        assert_eq!(asking.since_protocol(), crate::ALWAYS_ASK_PROTOCOL_VERSION);
        let plain = submit(xshell_execution::PolicyConfig {
            denied: vec!["run_shell: rm *".into()],
            ..Default::default()
        });
        assert_eq!(plain.since_protocol(), crate::MIN_SESSION_PROTOCOL_VERSION);
    }

    #[test]
    fn bootstrap_decision_matrix_distinguishes_remote_repairs() {
        assert_eq!(
            RemoteDaemonProbe::MissingBinary.required_action(),
            RemoteBootstrapAction::Install
        );
        assert_eq!(
            report(
                crate::MIN_SESSION_PROTOCOL_VERSION - 1,
                DaemonProbeStatus::Unavailable {
                    message: "not running".into(),
                },
            )
            .required_action(),
            RemoteBootstrapAction::Upgrade {
                binary_version: "0.2.0".into(),
                supported_protocol_version: crate::MIN_SESSION_PROTOCOL_VERSION - 1,
            }
        );
        assert_eq!(
            report(
                SESSION_PROTOCOL_VERSION,
                DaemonProbeStatus::Unavailable {
                    message: "not running".into(),
                },
            )
            .required_action(),
            RemoteBootstrapAction::Start
        );
        assert!(matches!(
            report(
                SESSION_PROTOCOL_VERSION,
                DaemonProbeStatus::Incompatible {
                    code: "protocol_version".into(),
                    message: "old daemon".into(),
                },
            )
            .required_action(),
            RemoteBootstrapAction::Restart { reason } if reason == "old daemon"
        ));
        assert_eq!(
            report(
                SESSION_PROTOCOL_VERSION,
                DaemonProbeStatus::Ready {
                    protocol_version: SESSION_PROTOCOL_VERSION,
                    host_id: "host-id".into(),
                    host_alias: "host".into(),
                    user: "user".into(),
                },
            )
            .required_action(),
            RemoteBootstrapAction::Connect
        );
        assert_eq!(
            report(
                SESSION_PROTOCOL_VERSION,
                DaemonProbeStatus::Rejected {
                    code: "policy".into(),
                    message: "denied".into(),
                },
            )
            .required_action(),
            RemoteBootstrapAction::Rejected {
                code: "policy".into(),
                message: "denied".into(),
            }
        );
    }

    #[test]
    fn parses_missing_binary_and_versioned_report() {
        let missing = ExitStatus::from_raw(127 << 8);
        assert_eq!(
            parse_remote_probe(missing, b"").unwrap(),
            RemoteDaemonProbe::MissingBinary
        );

        let bytes = serde_json::to_vec(&DaemonProbeReport {
            schema_version: DAEMON_PROBE_SCHEMA_VERSION,
            binary_version: "0.2.0".into(),
            supported_protocol_version: SESSION_PROTOCOL_VERSION,
            min_supported_protocol_version: Some(crate::MIN_SESSION_PROTOCOL_VERSION),
            daemon: DaemonProbeStatus::Unavailable {
                message: "socket missing".into(),
            },
        })
        .unwrap();
        assert!(matches!(
            parse_remote_probe(ExitStatus::from_raw(0), &bytes).unwrap(),
            RemoteDaemonProbe::Report(DaemonProbeReport {
                min_supported_protocol_version: Some(crate::MIN_SESSION_PROTOCOL_VERSION),
                daemon: DaemonProbeStatus::Unavailable { .. },
                ..
            })
        ));

        // A binary from before negotiation reports no minimum.
        let old = br#"{"schema_version":1,"binary_version":"0.2.0","supported_protocol_version":35,"daemon_status":"unavailable","message":"missing"}"#;
        assert!(matches!(
            parse_remote_probe(ExitStatus::from_raw(0), old).unwrap(),
            RemoteDaemonProbe::Report(DaemonProbeReport {
                supported_protocol_version: 35,
                min_supported_protocol_version: None,
                ..
            })
        ));
    }

    #[test]
    fn rejects_unknown_or_oversized_probe_responses() {
        let unknown_schema = br#"{"schema_version":2,"binary_version":"0.2.0","supported_protocol_version":11,"daemon_status":"unavailable","message":"missing"}"#;
        assert!(
            parse_remote_probe(ExitStatus::from_raw(0), unknown_schema)
                .unwrap_err()
                .to_string()
                .contains("requires 1")
        );
        assert!(
            parse_remote_probe(
                ExitStatus::from_raw(0),
                &vec![b'x'; MAX_REMOTE_PROBE_BYTES + 1]
            )
            .unwrap_err()
            .to_string()
            .contains("exceeds")
        );
    }

    #[test]
    fn maps_supported_uname_outputs_to_release_targets() {
        assert_eq!(
            parse_remote_target(b"Darwin arm64\n").unwrap().as_str(),
            "aarch64-apple-darwin"
        );
        assert_eq!(
            parse_remote_target(b"Linux x86_64\n").unwrap().as_str(),
            "x86_64-unknown-linux-musl"
        );
        assert!(parse_remote_target(b"FreeBSD amd64\n").is_err());
        assert!(parse_remote_target(b"Linux\n").is_err());
    }

    /// A repair runs a fixed argument vector. The destination is handed to
    /// `ssh` separately and after `--`, and nothing from the probe response
    /// reaches the remote command, so a hostile or malformed probe reply cannot
    /// extend what executes on the host.
    #[test]
    fn a_repair_runs_a_fixed_remote_command() {
        assert_eq!(
            RemoteRepair::Start.remote_command(),
            ["xshelld", "service", "start"]
        );
        assert_eq!(
            RemoteRepair::Restart.remote_command(),
            ["xshelld", "service", "restart"]
        );

        for repair in [RemoteRepair::Start, RemoteRepair::Restart] {
            for argument in repair.remote_command() {
                assert!(
                    argument
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric()),
                    "{argument:?} must stay a bare token with no shell metacharacters"
                );
            }
        }
    }

    /// The repair set is derived from the decision matrix, so a future action
    /// variant cannot silently become remotely repairable.
    #[test]
    fn repairs_cover_exactly_the_actions_that_need_no_new_bytes() {
        assert_eq!(
            RemoteRepair::for_action(&RemoteBootstrapAction::Start),
            Some(RemoteRepair::Start)
        );
        assert_eq!(
            RemoteRepair::for_action(&RemoteBootstrapAction::Restart {
                reason: "protocol drift".into()
            }),
            Some(RemoteRepair::Restart)
        );
        assert_eq!(
            RemoteRepair::for_action(&RemoteBootstrapAction::Install),
            None
        );
        assert_eq!(
            RemoteRepair::for_action(&RemoteBootstrapAction::Upgrade {
                binary_version: "0.1.0".into(),
                supported_protocol_version: 9,
            }),
            None
        );
        assert_eq!(
            RemoteRepair::for_action(&RemoteBootstrapAction::Connect),
            None
        );
    }
}
