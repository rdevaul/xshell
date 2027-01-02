use serde::{Deserialize, Serialize};
use std::env;
use std::path::PathBuf;
use xshell_core::ChatMessage;
use xshell_execution::{ApprovalDecision, ApprovalPolicy, ExecutionEvent};

// Version 12 adds an explicit stopping phase so controllers do not report a
// cancellation request as complete while owned process cleanup is still in
// progress. Version 13 adds `ExecutionEvent::AutoContinued` and the
// `reasoning` and `finish_reason` fields on `ExecutionEvent::AgentResponse`.
// Version 14 adds the `delegate_task` subagent events (`SubagentStarted`,
// `Subagent`, `SubagentFinished`). Version 17 adds `source` on
// `ApprovalReply` and `basis` and `approval` on `ExecutionEvent::ToolDecision`.
// Version 18 adds the `blocked_path` decision basis. Version 19 adds
// `tool_output_bytes` to the turn limits. Version 20 adds the
// `tool_declared` gate reason on `ExecutionEvent::ApprovalRequested`, sent for
// provided tools that require approval. Version 21 adds
// `SessionEventKind::TurnSummary`. Version 22 adds `tools` on
// `SessionCreation` and `SessionDescriptor`. Version 23 adds `vision` to
// `ModelBinding`. Version 24 adds `ClientRequest::LocateTurn` and durable
// turn records. Version 25 adds `UploadImage`, `images` on
// `TurnInput::Agent`, the `view_image` tool and `images` on
// `ExecutionEvent::ToolResult`. Version 26 adds the control `token` on
// `ClientRequest::Open` and refuses unauthenticated requests (F27). Version 27
// adds `AttachImage` and `ViewImage`, which read an image file on the session
// host. Version 28 adds `shell` on `SessionCreation` and `SessionDescriptor`.
// Version 29 adds `anthropic` on `ModelBinding` and `provider_blocks` on
// `ChatMessage`. Version 30 adds `cache_ttl` on `AnthropicSettings`. Version
// 31 adds `context_management`, `compact_at_tokens` and `compact_instructions`
// on `AnthropicSettings`, and `compactions` on `TokenUsage`. Version 32 adds
// `target` on `ExecutionEvent::ApprovalRequested` and
// `ExecutionEvent::WaitingForJobs`, and the `auto_sensitive` approval policy.
// Version 33 adds `kind`, `tokens_before` and `tokens_after` on
// `CompactionReport`: `ExecutionEvent::HistoryCompacted` now also reports a
// provider's compaction. Version 34 adds `history` on `AnthropicSettings`.
// Version 35 adds `api_key_command` on `ModelBinding` and
// `ExecutionEvent::CredentialRefreshed`. Version 36 adds `tokens` on
// `TurnLimits`, `limit` on `TokenMeasure`, and the `auto` value of
// `cache_ttl` on `AnthropicSettings`. Version 37 adds `min_protocol_version`
// on the open request: the two sides now agree on a version in the range
// both speak (see `negotiate_protocol`).
// Version 38 adds `ExecutionEvent::ProviderRetry` and `provider_retries` on
// `TurnLimits`. The minimum stays: an older client is not sent the event,
// and an older daemon that ignores the limit only does not retry.
// Version 39 adds `subagents` on `ModelBinding`, `model` on
// `ExecutionEvent::SubagentStarted`, and `last_prompt` on `TokenMeasure`.
// The minimum stays: a client does not send a binding with subagents to an
// older daemon, which would run them on the session's model.
// Version 40 adds `approval_key` on the accepted response and on the approve
// request (F27): approving a call takes the key the daemon gave to the
// client that submitted the turn. The minimum rises to 40: the daemon must
// not serve a client that would approve without a key, and a client's
// approvals would be refused by a daemon it could otherwise speak to.
//
// 41 adds the skill-management requests (docs/signed-skills.md §5.1).
//
// Version 42 adds `outcome` on `ExecutionEvent::ToolResult`. The minimum
// stays: an older client ignores the field, and an event from an older
// daemon reads as having no outcome.
//
// Version 43 adds `openai` on `ModelBinding`. The minimum stays: a client
// does not send a binding with OpenAI settings to an older daemon, which
// would speak Chat Completions without them.
//
// Version 44 adds `ClientRequest::Rename`. The minimum stays: a client does
// not send it to an older daemon, which would not know it.
//
// Version 45 adds the `always_ask` list of an approval policy: on a policy a
// client submits, and as the list a decision's basis can name. The minimum
// stays: a client does not send such a policy to an older daemon, which
// would reject it, and an older client is sent a decision made by the list
// without its basis (see `EventBatch::for_protocol`).
//
// Version 46 adds `recap` on `SessionDescriptor`. The minimum stays: an
// older client ignores the field, and an older daemon sends none.
//
// Version 47 adds `ClientRequest::Steer` and `ExecutionEvent::Steered`
// (docs/steering.md). The minimum stays: a client does not send the request
// to an older daemon, and queues the message for the next turn instead; an
// older client is not sent the event.
//
// Version 48 adds `max_parallel_subagents` on `TurnLimits`. The minimum
// stays: an older daemon ignores the limit and runs a response's subagents
// one after another, which no limit forbids.
//
// Version 49 adds `think` on `ModelBinding` (docs/thinking.md). The minimum
// stays: a client does not send a binding with a think level to an older
// daemon, which would run the model at its default thinking.
pub const SESSION_PROTOCOL_VERSION: u32 = 49;
/// The session protocol that added [`ModelBinding::think`].
pub const THINK_PROTOCOL_VERSION: u32 = 49;
/// The protocol that added steering a running turn.
pub const STEER_PROTOCOL_VERSION: u32 = 47;
/// The protocol that added renaming a session.
pub const RENAME_PROTOCOL_VERSION: u32 = 44;
/// The protocol that added the `always_ask` list of an approval policy.
pub const ALWAYS_ASK_PROTOCOL_VERSION: u32 = 45;

/// The session protocol that added the skill requests.
pub const SKILLS_PROTOCOL_VERSION: u32 = 41;

/// The session protocol that added [`ModelBinding::openai`].
pub const OPENAI_SETTINGS_PROTOCOL_VERSION: u32 = 43;

/// The session protocol that added [`ModelBinding::subagents`].
pub const SUBAGENT_MODELS_PROTOCOL_VERSION: u32 = 39;

/// The oldest session protocol this build speaks. A peer may be as old as
/// this, so everything newer is sent only to a peer that agreed to a version
/// that has it:
///
/// - the daemon holds back an event an older client cannot read
///   ([`SessionEventKind::since_protocol`]);
/// - the client refuses to send a request an older daemon cannot serve
///   ([`crate::ClientRequest::since_protocol`]).
///
/// A change that neither rule can cover raises this to the version that
/// makes it: a new value in a field both versions send (an older peer fails
/// to read it), a field an older daemon would ignore when ignoring it is
/// unsafe, or a change in what an existing message means.
///
/// Version 40 changed what approving a call takes (the turn's approval
/// key), so nothing older is served.
pub const MIN_SESSION_PROTOCOL_VERSION: u32 = 40;

/// Whether this build speaks `version`.
pub fn speaks_protocol(version: u32) -> bool {
    (MIN_SESSION_PROTOCOL_VERSION..=SESSION_PROTOCOL_VERSION).contains(&version)
}

/// The version to speak with a peer that speaks `peer_min..=peer_max`: the
/// newest both sides speak, or `None` when the ranges do not meet.
pub fn negotiate_protocol(peer_min: u32, peer_max: u32) -> Option<u32> {
    let version = peer_max.min(SESSION_PROTOCOL_VERSION);
    (peer_min <= peer_max && version >= peer_min && version >= MIN_SESSION_PROTOCOL_VERSION)
        .then_some(version)
}
pub const DAEMON_PROBE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonProbeReport {
    pub schema_version: u32,
    pub binary_version: String,
    /// The newest session protocol the binary speaks.
    pub supported_protocol_version: u32,
    /// The oldest it speaks. Absent from a binary that speaks only one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_supported_protocol_version: Option<u32>,
    #[serde(flatten)]
    pub daemon: DaemonProbeStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "daemon_status", rename_all = "snake_case")]
pub enum DaemonProbeStatus {
    Ready {
        protocol_version: u32,
        host_id: String,
        host_alias: String,
        user: String,
    },
    Incompatible {
        code: String,
        message: String,
    },
    Rejected {
        code: String,
        message: String,
    },
    Unavailable {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    pub enabled: bool,
    pub required: bool,
    /// Human-facing name advertised by this daemon. When omitted, xshelld
    /// uses the operating-system hostname.
    pub host_alias: Option<String>,
    pub socket: Option<PathBuf>,
    pub state_directory: Option<PathBuf>,
    pub default_session: String,
    pub pty_escape: String,
    /// Most permissive approval policy this daemon will apply to any turn,
    /// regardless of what a client requests. Defaults to `ask`, so a client
    /// on another host cannot turn on unattended shell execution here without
    /// the daemon's operator opting in.
    pub max_approval: ApprovalPolicy,
    /// Glob patterns (relative to the session cwd, or bare file names) for
    /// paths whose reads and listings need approval even though the tool is
    /// otherwise read-only. `None` uses the built-in defaults; an empty list
    /// disables the check.
    pub sensitive_paths: Option<Vec<String>>,
    /// Session-wide default for conversation-history compaction, applied
    /// before provider requests and after completed turns. A model profile's
    /// own `max_history_bytes` takes precedence. Omit to keep full history.
    pub compaction: xshell_execution::CompactionConfig,
    /// The most generous turn limits this daemon applies, whatever a client
    /// requests. Unset fields take the built-in `relaxed` profile's values,
    /// so clients can choose `relaxed` unless the operator lowers this.
    pub max_limits: xshell_execution::LimitSettings,
    /// The approval policy every turn on this daemon is decided by. A
    /// client's policy can only restrict it.
    pub approval_policy: xshell_execution::PolicyConfig,
    /// Sensitivity classes: paths agent read tools need approval for
    /// (`prompt`, added to `sensitive_paths`) or may never read (`block`).
    pub sensitivity: Vec<SensitivityClass>,
    /// Most sessions this daemon keeps at once, attached or not. Creating
    /// another is refused until one is closed, so detached runs cannot
    /// accumulate without bound.
    pub max_sessions: usize,
    /// Most turns (agent or `$`) running at once across all sessions. A
    /// submission beyond it is refused, so one long job cannot be joined by
    /// an unbounded number of others.
    pub max_concurrent_turns: usize,
    /// What sessions may ask for when they contain their shell commands
    /// (see [`crate::ShellBounds`]).
    pub shell: crate::ShellBounds,
    /// Signed skills: off unless the operator turns them on (see
    /// docs/signed-skills.md).
    pub skills: crate::SkillsConfig,
    /// Run agent shell commands through an executor rather than starting
    /// them here (docs/fabric-executor-design.md). Off by default.
    pub executor: crate::ExecutorConfig,
}

/// Built-in `max_sessions`.
pub const DEFAULT_MAX_SESSIONS: usize = 256;
/// Built-in `max_concurrent_turns`.
pub const DEFAULT_MAX_CONCURRENT_TURNS: usize = 8;

/// A request refused because a daemon-wide budget is spent: too many
/// sessions or too many running turns. Reported to clients with the error
/// code `capacity`, so a supervisor can retry later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapacityExhausted {
    pub message: String,
}

/// An approval refused because it did not carry the turn's approval key.
/// Reported to clients with the error code `approval_unauthorized`. The
/// call is still waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalUnauthorized;

impl std::fmt::Display for ApprovalUnauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "only the client that started this turn can approve its calls; this one can deny \
the call, or cancel the turn and submit it again",
        )
    }
}

impl std::error::Error for ApprovalUnauthorized {}

impl std::fmt::Display for CapacityExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CapacityExhausted {}

/// A set of path patterns and what agent read tools must do with them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SensitivityClass {
    pub action: SensitivityAction,
    pub patterns: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SensitivityAction {
    /// Reads need approval, as for `sensitive_paths`.
    Prompt,
    /// Reads are refused in every mode, whatever the policy says.
    Block,
}

impl SessionConfig {
    pub fn sensitive_paths(&self) -> xshell_execution::SensitivePaths {
        let base: Vec<String> = match &self.sensitive_paths {
            None => xshell_execution::DEFAULT_SENSITIVE_PATTERNS
                .iter()
                .map(|pattern| (*pattern).to_owned())
                .collect(),
            Some(patterns) => patterns.clone(),
        };
        xshell_execution::SensitivePaths::new(
            base.into_iter()
                .chain(self.class_patterns(SensitivityAction::Prompt)),
        )
    }

    /// Paths agent read tools may never read: the configured `block`
    /// classes. Daemons and clients use [`Self::protected_paths`], which
    /// adds xshell's own files.
    pub fn blocked_paths(&self) -> xshell_execution::SensitivePaths {
        xshell_execution::SensitivePaths::new(self.class_patterns(SensitivityAction::Block))
    }

    /// The `block` classes plus xshell's own state, which agent read tools
    /// may never read whatever the configuration says (finding F24): the
    /// session state directory (every durable session's history, the image
    /// store, turn records), the audit log directory, and the configuration
    /// file. Without this, a session whose working directory is the home
    /// directory could read back, without approval, a secret it was once
    /// approved to see, or another session's conversation.
    ///
    /// Each is anchored to its resolved absolute path. The configuration
    /// file's whole directory is blocked only when it is xshell's own
    /// (named `xshell`), so `--config ./xshell.toml` in a project does not
    /// block the project.
    /// `state_directory` is the one in use, when a command line chose it;
    /// otherwise the configured or default one.
    pub fn protected_paths(
        &self,
        state_directory: Option<&std::path::Path>,
        config_file: Option<&std::path::Path>,
        audit_directory: Option<&std::path::Path>,
    ) -> xshell_execution::SensitivePaths {
        let mut patterns: Vec<String> = self.class_patterns(SensitivityAction::Block).collect();
        let mut directories: Vec<PathBuf> = Vec::new();
        directories.extend(
            state_directory
                .map(std::path::Path::to_path_buf)
                .or_else(|| self.resolved_state_directory()),
        );
        directories.extend(audit_directory.map(std::path::Path::to_path_buf));
        if let Some(parent) = config_file
            .and_then(std::path::Path::parent)
            .filter(|parent| parent.file_name().is_some_and(|name| name == "xshell"))
        {
            directories.push(parent.to_path_buf());
        }
        // The service's logs hold session names, working directories and
        // client errors (F32).
        directories.extend(service_log_directory());
        for directory in &directories {
            patterns.push(format!("{}/**", anchored(directory)));
        }
        if let Some(file) = config_file {
            patterns.push(anchored(file));
        }
        // The skill trust files and a store kept outside the state
        // directory: an agent may neither read nor change who it trusts.
        let skill_paths = self.skills.protected_paths();
        for path in &skill_paths {
            patterns.push(anchored(path));
            patterns.push(format!("{}/**", anchored(path)));
        }
        // An audit signing key, wherever an audit directory is: one that
        // `xshell-auditd --directory` names is not known here.
        patterns.push("signing-key".to_owned());
        // The same files and directories by identity, so that another path
        // to them (a firmlink, a bind mount) is blocked as well.
        xshell_execution::SensitivePaths::new(patterns).with_protected(
            directories
                .into_iter()
                .chain(config_file.map(std::path::Path::to_path_buf))
                .chain(skill_paths),
        )
    }

    fn class_patterns(&self, action: SensitivityAction) -> impl Iterator<Item = String> + '_ {
        self.sensitivity
            .iter()
            .filter(move |class| class.action == action)
            .flat_map(|class| class.patterns.iter().cloned())
    }

    /// The parsed approval policy and warnings about entries it overrides.
    pub fn approval_policy(&self) -> anyhow::Result<(xshell_execution::Policy, Vec<String>)> {
        xshell_execution::Policy::parse(&self.approval_policy)
            .map_err(|error| error.context("in session_fabric.approval_policy"))
    }

    /// The ceiling `max_limits` describes: the built-in `relaxed` profile
    /// with the configured fields replaced.
    pub fn limit_ceiling(&self) -> anyhow::Result<xshell_execution::TurnLimits> {
        self.max_limits
            .apply_to(xshell_execution::TurnLimits::relaxed())
            .map_err(|error| error.context("in session_fabric.max_limits"))
    }

    /// Check the daemon-wide budgets: each must allow at least one.
    pub fn validate_budgets(&self) -> anyhow::Result<()> {
        for (name, value) in [
            ("max_sessions", self.max_sessions),
            ("max_concurrent_turns", self.max_concurrent_turns),
        ] {
            if value == 0 {
                anyhow::bail!("session_fabric.{name} must be at least 1");
            }
        }
        Ok(())
    }
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            required: true,
            host_alias: None,
            socket: None,
            state_directory: None,
            default_session: "default".into(),
            pty_escape: "ctrl-]".into(),
            max_approval: ApprovalPolicy::Ask,
            sensitive_paths: None,
            compaction: xshell_execution::CompactionConfig::default(),
            max_limits: xshell_execution::LimitSettings::default(),
            approval_policy: xshell_execution::PolicyConfig::default(),
            sensitivity: Vec::new(),
            max_sessions: DEFAULT_MAX_SESSIONS,
            max_concurrent_turns: DEFAULT_MAX_CONCURRENT_TURNS,
            shell: crate::ShellBounds::default(),
            skills: crate::SkillsConfig::default(),
            executor: crate::ExecutorConfig::default(),
        }
    }
}

impl SessionConfig {
    pub fn resolved_state_directory(&self) -> Option<PathBuf> {
        self.state_directory
            .clone()
            .or_else(default_state_directory)
    }

    pub fn resolved_socket(&self) -> Option<PathBuf> {
        self.socket.clone().or_else(|| {
            self.resolved_state_directory()
                .map(|directory| directory.join("xshelld.sock"))
        })
    }
}

/// Where the per-user service writes `xshelld`'s output: the directory
/// `xshelld service install` gives the service manager.
pub fn service_log_directory() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Logs/xshell")
    } else {
        home.join(".local/state/xshell")
    })
}

/// `path` as an anchored pattern: canonical where it exists (matching is on
/// canonical paths), absolute otherwise, without a trailing `/`.
fn anchored(path: &std::path::Path) -> String {
    let resolved = path
        .canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn default_state_directory() -> Option<PathBuf> {
    if let Some(directory) = env::var_os("XDG_STATE_HOME") {
        return Some(PathBuf::from(directory).join("xshell/sessions"));
    }
    let home = PathBuf::from(env::var_os("HOME")?);
    #[cfg(target_os = "macos")]
    return Some(home.join("Library/Application Support/xshell/sessions"));
    #[cfg(not(target_os = "macos"))]
    Some(home.join(".local/state/xshell/sessions"))
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PersistenceMode {
    Ephemeral,
    Daemon,
    Durable,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    HostOnly,
    Fabric,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    SingleUser,
    MultiUserReserved,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentRole {
    Owner,
    Operator,
    Viewer,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Attached,
    Detached,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTurnPhase {
    Running,
    WaitingApproval,
    Stopping,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionActivity {
    #[default]
    Idle,
    AgentTurn {
        turn_id: String,
        phase: AgentTurnPhase,
    },
    InteractiveProcess {
        command: String,
        attached: bool,
    },
}

impl SessionActivity {
    pub fn is_interactive_process(&self) -> bool {
        matches!(self, Self::InteractiveProcess { .. })
    }
}

impl<'de> Deserialize<'de> for SessionActivity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum LegacyActivity {
            Idle,
            Running,
            WaitingApproval,
        }

        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum CurrentActivity {
            Idle,
            AgentTurn {
                turn_id: String,
                phase: AgentTurnPhase,
            },
            InteractiveProcess {
                command: String,
                attached: bool,
            },
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum ActivityRepresentation {
            Legacy(LegacyActivity),
            Current(CurrentActivity),
        }

        Ok(match ActivityRepresentation::deserialize(deserializer)? {
            ActivityRepresentation::Legacy(LegacyActivity::Idle)
            | ActivityRepresentation::Current(CurrentActivity::Idle) => Self::Idle,
            ActivityRepresentation::Legacy(LegacyActivity::Running) => Self::AgentTurn {
                turn_id: String::new(),
                phase: AgentTurnPhase::Running,
            },
            ActivityRepresentation::Legacy(LegacyActivity::WaitingApproval) => Self::AgentTurn {
                turn_id: String::new(),
                phase: AgentTurnPhase::WaitingApproval,
            },
            ActivityRepresentation::Current(CurrentActivity::AgentTurn { turn_id, phase }) => {
                Self::AgentTurn { turn_id, phase }
            }
            ActivityRepresentation::Current(CurrentActivity::InteractiveProcess {
                command,
                attached,
            }) => Self::InteractiveProcess { command, attached },
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelBinding {
    pub profile_name: Option<String>,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key_env: Option<String>,
    /// Use the credential command of the session host's own profile named
    /// `profile_name`. The command itself never travels: a host runs only
    /// what its own configuration names.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub api_key_command: bool,
    /// Per-model history budget, overriding `session_fabric.compaction`.
    /// Travels with the binding so a session switched to a small-context
    /// model is compacted for that model, wherever the daemon runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_history_bytes: Option<usize>,
    /// The model's context window in tokens. Travels with the binding for the
    /// same reason `max_history_bytes` does: the enforced budget must follow
    /// the model, not the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<usize>,
    /// Tokens held back for the model's reply when `context_tokens` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_output_tokens: Option<usize>,
    /// Whether the model takes images; without it they are sent as text
    /// placeholders. Absent in sessions saved before images.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vision: bool,
    /// How many of the most recent images a request carries as images; the
    /// earlier ones are sent as placeholders. Travels with the binding, as
    /// the limit belongs to the endpoint. Absent: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_images: Option<usize>,
    /// Settings for the Anthropic provider, from the client's profile.
    /// Absent for other providers and in sessions saved before them.
    #[serde(
        default,
        skip_serializing_if = "xshell_core::AnthropicSettings::is_default"
    )]
    pub anthropic: xshell_core::AnthropicSettings,
    /// Settings for the OpenAI provider, from the client's profile. Absent
    /// for other providers and in sessions saved before them.
    #[serde(
        default,
        skip_serializing_if = "xshell_core::OpenAiSettings::is_default"
    )]
    pub openai: xshell_core::OpenAiSettings,
    /// How hard the model thinks, from the profile's `think` or `//think`.
    /// Absent: nothing is sent for it, and the model's default applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub think: Option<xshell_core::ThinkLevel>,
    /// The models the session's `delegate_task` subagents run on. Absent,
    /// they run on this model. The daemon checks each binding's credential
    /// route as it does this one's, so a subagent's model is chosen by the
    /// client and the host's configuration, never by the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Box<SubagentBindings>>,
}

/// Which models a session's subagents run on (see
/// [`ModelBinding::subagents`]). A binding here names no subagents of its
/// own: subagents do not delegate.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubagentBindings {
    /// For every subagent, unless `inherit` covers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<ModelBinding>,
    /// For a subagent given its parent's tools (`"tools": "inherit"`),
    /// which can act rather than only read. Falls back to `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit: Option<ModelBinding>,
}

impl SubagentBindings {
    /// The binding for a subagent given `tools`, if it has its own.
    pub fn for_tools(&self, tools: xshell_execution::DelegatedTools) -> Option<&ModelBinding> {
        match tools {
            xshell_execution::DelegatedTools::Inherit => {
                self.inherit.as_ref().or(self.default.as_ref())
            }
            xshell_execution::DelegatedTools::ReadOnly => self.default.as_ref(),
        }
    }

    /// Each binding present, with the role it has.
    pub fn bindings(&self) -> impl Iterator<Item = (&'static str, &ModelBinding)> {
        [("default", &self.default), ("inherit", &self.inherit)]
            .into_iter()
            .filter_map(|(role, binding)| Some((role, binding.as_ref()?)))
    }
}

impl ModelBinding {
    /// The session protocol that added the newest thing this binding sets,
    /// its subagents' bindings included, or `None` when every protocol this
    /// build speaks carries all of it.
    pub fn since_protocol(&self) -> Option<u32> {
        let openai = (!self.openai.is_default()).then_some(OPENAI_SETTINGS_PROTOCOL_VERSION);
        let own = openai.max(self.think.map(|_| THINK_PROTOCOL_VERSION));
        let subagents = self.subagents.as_ref().map(|subagents| {
            subagents
                .bindings()
                .filter_map(|(_, binding)| binding.since_protocol())
                .fold(SUBAGENT_MODELS_PROTOCOL_VERSION, u32::max)
        });
        own.max(subagents)
    }

    /// How events and audit records name the model: its profile and model
    /// id, or the model id alone.
    pub fn label(&self) -> String {
        match &self.profile_name {
            Some(profile) if *profile != self.model => format!("{profile} ({})", self.model),
            _ => self.model.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionDescriptor {
    pub id: String,
    pub name: String,
    pub host_id: String,
    pub host_alias: String,
    pub user: String,
    pub model: ModelBinding,
    pub cwd: PathBuf,
    pub persistence: PersistenceMode,
    pub visibility: Visibility,
    pub access_mode: AccessMode,
    pub status: SessionStatus,
    #[serde(default)]
    pub activity: SessionActivity,
    pub attached_clients: u32,
    pub created_at_unix_ms: u64,
    pub last_active_at_unix_ms: u64,
    /// The tools this session's agent may use. Fixed when the session is
    /// created; sessions saved before it existed offer every tool.
    #[serde(default, skip_serializing_if = "SessionTools::is_all")]
    pub tools: SessionTools,
    /// Where this session's shell commands may work, with every path
    /// resolved. Fixed when the session is created; sessions saved before it
    /// existed are ambient.
    #[serde(default, skip_serializing_if = "crate::ShellContainment::is_ambient")]
    pub shell: crate::ShellContainment,
    /// The skills this session's agent may use, each pinned to the version
    /// that was current when the session was created. Fixed for the
    /// session's life; none when omitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SessionSkill>,
    /// What the session is about, written by the daemon once it has been
    /// idle a while (docs/recap.md). None until the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recap: Option<SessionRecap>,
}

/// A session's recap: a few words, then a sentence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionRecap {
    /// Up to five words: what the session is doing.
    pub title: String,
    /// One sentence saying more.
    pub summary: String,
    pub made_at_unix_ms: u64,
    /// How many messages the history held when it was made: a recap is
    /// made again only once there are more.
    #[serde(default)]
    pub messages: usize,
}

/// A skill a session was given, pinned to one version
/// (docs/signed-skills.md §6.1). The session keeps exactly this version for
/// its life, even after the operator installs a newer one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionSkill {
    pub name: String,
    pub version: String,
    /// The SHA-256 of the version's `MANIFEST.json`.
    pub manifest_sha256: String,
    /// The trusted signer whose key signed it.
    pub signer: String,
    /// The signed description, which the model sees in the skills index.
    pub description: String,
    /// The files the skill may ask the agent to run; empty for an
    /// instruction-only skill.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<String>,
}

/// Which tools a session's agent may use, out of those its daemon offers:
/// the built-in tools and any tools compiled-in providers add.
///
/// A selection only narrows. It is fixed when the session is created, so a
/// session's authority never grows after the fact, and it bounds the
/// session's subagents too. A name the daemon does not offer is refused when
/// the session is created; if a later daemon build drops a tool, a restored
/// session simply no longer gets it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionTools {
    /// Every tool the daemon offers.
    #[default]
    All,
    /// Only these tools, by name. An empty list leaves the agent no tools.
    Only(Vec<String>),
}

impl SessionTools {
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSnapshot {
    pub descriptor: SessionDescriptor,
    pub history: Vec<ChatMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionCreation {
    pub name: String,
    pub model: ModelBinding,
    pub cwd: PathBuf,
    pub persistence: PersistenceMode,
    pub visibility: Visibility,
    pub history: Vec<ChatMessage>,
    /// The tools the session's agent may use; every tool when omitted.
    #[serde(default, skip_serializing_if = "SessionTools::is_all")]
    pub tools: SessionTools,
    /// Where the session's shell commands may work; ambient when omitted.
    #[serde(default, skip_serializing_if = "crate::ShellContainment::is_ambient")]
    pub shell: crate::ShellContainment,
    /// The installed skills the session's agent may use, by name. The daemon
    /// pins each to its current version. None when omitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnInput {
    Agent {
        message: String,
        /// Images attached to the message, already stored in the session
        /// (see `UploadImage`). Absent when there are none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<xshell_core::ImageRef>,
    },
    Shell {
        command: String,
    },
}

impl TurnInput {
    /// An agent message without images.
    pub fn agent(message: impl Into<String>) -> Self {
        Self::Agent {
            message: message.into(),
            images: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEventKind {
    TurnStarted {
        input: TurnInput,
        /// The policy actually applied after clamping to the daemon's
        /// `max_approval` ceiling.
        approval: ApprovalPolicy,
        /// The policy the client asked for, when it differed from `approval`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_approval: Option<ApprovalPolicy>,
        /// The limits an agent turn runs under, after clamping to the
        /// daemon's `max_limits`. Absent for `$` commands.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limits: Option<xshell_execution::TurnLimits>,
        /// The limits the client asked for, when clamping lowered them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_limits: Option<xshell_execution::TurnLimits>,
    },
    Execution {
        event: ExecutionEvent,
    },
    ShellOutput {
        stream: String,
        text: String,
    },
    WorkingDirectoryChanged {
        cwd: PathBuf,
    },
    ShellFinished {
        command: String,
        status: String,
    },
    TurnCompleted,
    TurnFailed {
        message: String,
        /// Why the turn failed, when that is one of the causes clients act
        /// on. Absent for other failures and in journals written before the
        /// field existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<TurnFailureReason>,
    },
    TurnCancelled,
    /// What an agent turn used and where its audit records are. Sent just
    /// before the turn's terminal event; absent from journals written
    /// before it existed and for `$` commands.
    TurnSummary {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<xshell_execution::TurnUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audit: Option<TurnAuditRef>,
    },
}

impl SessionEventKind {
    /// The session protocol version that introduced this event. The daemon
    /// does not send it to a client that agreed to an older one.
    ///
    /// The matches name every variant, so a new one does not compile until
    /// its version is given here. Give a new variant the version that adds
    /// it; if a client that never sees it would misbehave (wait for it, or
    /// miss a decision it must make), raise
    /// [`MIN_SESSION_PROTOCOL_VERSION`] instead.
    pub fn since_protocol(&self) -> u32 {
        match self {
            Self::Execution { event } => match event {
                ExecutionEvent::TextDelta { .. }
                | ExecutionEvent::AgentResponse { .. }
                | ExecutionEvent::AutoContinued { .. }
                | ExecutionEvent::ToolRequested { .. }
                | ExecutionEvent::WaitingForJobs { .. }
                | ExecutionEvent::ApprovalRequested { .. }
                | ExecutionEvent::ToolDecision { .. }
                | ExecutionEvent::ToolSkipped { .. }
                | ExecutionEvent::ToolResult { .. }
                | ExecutionEvent::TurnAborted
                | ExecutionEvent::HistoryCompacted { .. }
                | ExecutionEvent::CredentialRefreshed { .. }
                | ExecutionEvent::SubagentStarted { .. }
                | ExecutionEvent::Subagent { .. }
                | ExecutionEvent::SubagentFinished { .. } => MIN_SESSION_PROTOCOL_VERSION,
                // A client that never sees it sees a pause and then the
                // response, as before retries existed.
                ExecutionEvent::ProviderRetry { .. } => 38,
                // Only a client that steers needs it; one that cannot never
                // sends a message to steer with.
                ExecutionEvent::Steered { .. } => STEER_PROTOCOL_VERSION,
            },
            Self::TurnStarted { .. }
            | Self::ShellOutput { .. }
            | Self::WorkingDirectoryChanged { .. }
            | Self::ShellFinished { .. }
            | Self::TurnCompleted
            | Self::TurnFailed { .. }
            | Self::TurnCancelled
            | Self::TurnSummary { .. } => MIN_SESSION_PROTOCOL_VERSION,
        }
    }
}

impl EventBatch {
    /// The batch for a client that agreed to `version`: events that version
    /// does not have are left out. Sequence numbers keep their gaps, and
    /// `next_sequence` still moves past the events left out.
    pub fn for_protocol(mut self, version: u32) -> Self {
        self.events
            .retain(|event| event.event.since_protocol() <= version);
        if version < ALWAYS_ASK_PROTOCOL_VERSION {
            for event in &mut self.events {
                if let SessionEventKind::Execution { event } = &mut event.event {
                    withhold_always_ask_basis(event);
                }
            }
        }
        self
    }
}

/// Remove the basis from a decision an `always_ask` entry made, for a
/// client that does not know the list and could not read its name. The
/// decision itself, and the prompt that follows it, reach the client as
/// they are.
fn withhold_always_ask_basis(event: &mut ExecutionEvent) {
    match event {
        ExecutionEvent::ToolDecision { basis, .. } => {
            if matches!(
                basis,
                Some(xshell_execution::DecisionBasis::Entry {
                    list: xshell_execution::PolicyList::AlwaysAsk,
                    ..
                })
            ) {
                *basis = None;
            }
        }
        ExecutionEvent::Subagent { event, .. } => withhold_always_ask_basis(event),
        _ => {}
    }
}

/// Where an agent turn's records are in the audit log, so a supervisor can
/// verify the turn there instead of trusting the event stream (H1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnAuditRef {
    /// The audit-service session holding the turn's `turn_finished` record.
    pub audit_session_id: String,
    /// The sequence of the turn's first record (its `input`). Absent when
    /// that record is in another audit session, because the connection was
    /// replaced during the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_sequence: Option<u64>,
    /// The sequence of the turn's `turn_finished` record.
    pub last_sequence: u64,
    /// The hash of that record, as the audit service acknowledged it.
    pub record_hash: String,
}

/// A failure cause a client can act on without parsing the message.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnFailureReason {
    /// A turn limit ran out.
    BudgetExhausted,
    /// Required auditing failed, so the turn was stopped.
    AuditUnavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionEvent {
    pub sequence: u64,
    pub turn_id: String,
    pub timestamp_unix_ms: u64,
    pub event: SessionEventKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventBatch {
    pub events: Vec<SessionEvent>,
    pub truncated_before: Option<u64>,
    pub next_sequence: u64,
    pub active_turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalReply {
    pub turn_id: String,
    pub call_id: String,
    pub decision: ApprovalDecision,
    /// Who answered, as the client reports it: a person at a terminal, or
    /// a headless run's approval channel. Recorded in the audit trail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<xshell_execution::ApprovalSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellCompletionCandidate {
    pub display: String,
    pub replacement: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellCompletionResult {
    pub start: usize,
    pub candidates: Vec<ShellCompletionCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ViewResource {
    pub path: PathBuf,
    pub media_type: String,
    pub content: String,
    pub byte_len: u64,
    pub sha256: String,
}

/// An image file read on the session host for the client to display.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageResource {
    pub path: PathBuf,
    pub media_type: String,
    /// The file's bytes, base64-encoded.
    pub data: String,
    pub byte_len: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PtySize {
    pub rows: u16,
    pub columns: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PtyTicket {
    pub pty_id: String,
    pub ticket: String,
    pub replay_from: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(model: &str, profile: Option<&str>) -> ModelBinding {
        ModelBinding {
            profile_name: profile.map(str::to_owned),
            provider: "openai".into(),
            model: model.into(),
            base_url: "http://localhost".into(),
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

    #[test]
    fn an_acting_subagent_falls_back_to_the_default_subagent_model() {
        use xshell_execution::DelegatedTools::{Inherit, ReadOnly};
        let reader = binding("reader", None);
        let actor = binding("actor", Some("tools"));
        let both = SubagentBindings {
            default: Some(reader.clone()),
            inherit: Some(actor.clone()),
        };
        assert_eq!(both.for_tools(ReadOnly), Some(&reader));
        assert_eq!(both.for_tools(Inherit), Some(&actor));
        let default_only = SubagentBindings {
            default: Some(reader.clone()),
            inherit: None,
        };
        assert_eq!(default_only.for_tools(Inherit), Some(&reader));
        // An acting model alone leaves read-only subagents on the parent's.
        let acting_only = SubagentBindings {
            default: None,
            inherit: Some(actor.clone()),
        };
        assert_eq!(acting_only.for_tools(ReadOnly), None);
        assert_eq!(
            acting_only
                .bindings()
                .map(|(role, _)| role)
                .collect::<Vec<_>>(),
            ["inherit"]
        );
        assert_eq!(actor.label(), "tools (actor)");
        assert_eq!(reader.label(), "reader");
        assert_eq!(binding("same", Some("same")).label(), "same");
    }

    #[test]
    fn a_binding_without_subagents_serializes_as_before() {
        let plain = binding("m", None);
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("subagents").is_none(), "{json}");
        let mut with = plain.clone();
        with.subagents = Some(Box::new(SubagentBindings {
            default: Some(binding("small", None)),
            inherit: None,
        }));
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["subagents"]["default"]["model"], "small");
        assert!(json["subagents"].get("inherit").is_none(), "{json}");
        assert_eq!(serde_json::from_value::<ModelBinding>(json).unwrap(), with);
    }

    #[test]
    fn negotiation_picks_the_newest_version_both_sides_speak() {
        const OLDEST: u32 = MIN_SESSION_PROTOCOL_VERSION;
        const NEWEST: u32 = SESSION_PROTOCOL_VERSION;
        for (peer_min, peer_max, expected) in [
            (OLDEST, NEWEST, Some(NEWEST)),
            (OLDEST, OLDEST, Some(OLDEST)),
            (1, OLDEST, Some(OLDEST)),
            (NEWEST, NEWEST + 9, Some(NEWEST)),
            (1, u32::MAX, Some(NEWEST)),
            (1, OLDEST - 1, None),
            (NEWEST + 1, NEWEST + 9, None),
            // A range written backwards is no range.
            (NEWEST + 1, OLDEST, None),
            (NEWEST + 9, NEWEST, None),
        ] {
            assert_eq!(
                negotiate_protocol(peer_min, peer_max),
                expected,
                "{peer_min}..={peer_max}"
            );
            if let Some(version) = expected {
                assert!(speaks_protocol(version));
            }
        }
        assert!(!speaks_protocol(OLDEST - 1));
        assert!(!speaks_protocol(NEWEST + 1));
    }

    #[test]
    fn a_batch_leaves_out_events_newer_than_the_agreed_protocol() {
        let event = |sequence, event| SessionEvent {
            sequence,
            turn_id: "turn".into(),
            timestamp_unix_ms: 0,
            event,
        };
        let batch = EventBatch {
            events: vec![
                event(4, SessionEventKind::TurnCompleted),
                event(
                    5,
                    SessionEventKind::Execution {
                        event: ExecutionEvent::TurnAborted,
                    },
                ),
            ],
            truncated_before: None,
            next_sequence: 6,
            active_turn_id: None,
        };
        // Every event this build has is one its oldest peer reads.
        for version in [MIN_SESSION_PROTOCOL_VERSION, SESSION_PROTOCOL_VERSION] {
            assert_eq!(batch.clone().for_protocol(version), batch);
        }
        // A decision an `always_ask` entry made reaches a client older than
        // the list without its basis, in a subagent's event as in the
        // agent's own; any other basis is left alone.
        let decision = |list| ExecutionEvent::ToolDecision {
            call_id: "call_1".into(),
            decision: xshell_execution::ApprovalDecision::Approve,
            basis: Some(xshell_execution::DecisionBasis::Entry {
                layer: xshell_execution::PolicyLayer::Base,
                list,
                entry: "run_shell: git push *".into(),
            }),
            approval: None,
        };
        let asked = EventBatch {
            events: vec![
                event(
                    1,
                    SessionEventKind::Execution {
                        event: decision(xshell_execution::PolicyList::AlwaysAsk),
                    },
                ),
                event(
                    2,
                    SessionEventKind::Execution {
                        event: ExecutionEvent::Subagent {
                            agent: "delegate-1".into(),
                            event: Box::new(decision(xshell_execution::PolicyList::AlwaysAsk)),
                        },
                    },
                ),
                event(
                    3,
                    SessionEventKind::Execution {
                        event: decision(xshell_execution::PolicyList::Denied),
                    },
                ),
            ],
            truncated_before: None,
            next_sequence: 4,
            active_turn_id: None,
        };
        assert_eq!(
            asked.clone().for_protocol(ALWAYS_ASK_PROTOCOL_VERSION),
            asked
        );
        let for_older = asked.clone().for_protocol(ALWAYS_ASK_PROTOCOL_VERSION - 1);
        let basis = |event: &SessionEvent| match &event.event {
            SessionEventKind::Execution {
                event: ExecutionEvent::ToolDecision { basis, .. },
            } => basis.clone(),
            SessionEventKind::Execution {
                event: ExecutionEvent::Subagent { event, .. },
            } => match event.as_ref() {
                ExecutionEvent::ToolDecision { basis, .. } => basis.clone(),
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(for_older.events.len(), 3);
        assert_eq!(basis(&for_older.events[0]), None);
        assert_eq!(basis(&for_older.events[1]), None);
        assert!(basis(&for_older.events[2]).is_some());
        // What is left is something the older client can read.
        for event in &for_older.events {
            assert!(!serde_json::to_string(event).unwrap().contains("always_ask"));
        }

        // A version before an event's own does not get it, and the cursor
        // still moves past it.
        let older = batch.clone().for_protocol(MIN_SESSION_PROTOCOL_VERSION - 1);
        assert!(older.events.is_empty());
        assert_eq!(older.next_sequence, 6);
    }

    #[test]
    fn f24_xshells_own_state_config_and_audit_are_always_blocked() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = root.join("state");
        let audit = root.join("audit");
        let config_dir = root.join("home/.config/xshell");
        for directory in [&state, &audit, &config_dir] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let config_file = config_dir.join("config.toml");
        std::fs::write(&config_file, "").unwrap();
        let config = SessionConfig::default();
        let blocked = config.protected_paths(Some(&state), Some(&config_file), Some(&audit));
        for path in [
            state.join("sessions.json"),
            state.join("images/abc/def"),
            state.clone(),
            audit.join("sessions/one.jsonl"),
            config_file.clone(),
            config_dir.join("other.toml"),
        ] {
            assert!(blocked.matches(&path), "{} was not blocked", path.display());
        }
        // Case variants are blocked too (F13 folding).
        let upper = state.join("SESSIONS.JSON");
        assert!(blocked.matches(&upper));
        // The same places are protected by identity, an audit signing key is
        // blocked wherever it is, and so are the service's logs (F32).
        for path in [&state, &audit, &config_dir, &config_file] {
            assert!(blocked.protected().contains(path), "{}", path.display());
        }
        assert!(blocked.matches(&root.join("elsewhere/audit/signing-key")));
        if let Some(logs) = service_log_directory() {
            assert!(blocked.matches(&logs.join("xshelld.err.log")));
            assert!(blocked.protected().contains(&logs));
        }
        // A project beside them is not.
        assert!(!blocked.matches(&root.join("project/src/main.rs")));

        // A config file outside an `xshell` directory blocks only itself.
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let local_config = project.join("xshell.toml");
        std::fs::write(&local_config, "").unwrap();
        let blocked = config.protected_paths(Some(&state), Some(&local_config), None);
        assert!(blocked.matches(&local_config));
        assert!(!blocked.matches(&project.join("README.md")));
    }

    #[test]
    fn the_skill_trust_files_and_an_outside_store_are_always_blocked() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let etc = root.join("etc/xshell");
        let store = root.join("srv/skills");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        let signers = etc.join("skill_signers");
        let revoked = etc.join("skill_revoked");
        std::fs::write(&signers, "").unwrap();
        std::fs::write(&revoked, "").unwrap();
        let config = SessionConfig {
            skills: crate::SkillsConfig {
                enabled: true,
                allowed_signers: Some(signers.clone()),
                revoked_keys: Some(revoked.clone()),
                store: Some(store.clone()),
                ..Default::default()
            },
            ..SessionConfig::default()
        };
        let blocked = config.protected_paths(Some(&root.join("state")), None, None);
        for path in [
            &signers,
            &revoked,
            &store,
            &store.join("yapcad/abc/SKILL.md"),
        ] {
            assert!(blocked.matches(path), "{} was not blocked", path.display());
        }
        for path in [&signers, &revoked, &store] {
            assert!(blocked.protected().contains(path), "{}", path.display());
        }
        assert!(!blocked.matches(&etc.join("other")));

        // `~` is the home directory, as elsewhere in the configuration.
        let home = crate::SkillsConfig {
            allowed_signers: Some("~/.config/xshell/skill_signers".into()),
            ..Default::default()
        };
        let expected =
            PathBuf::from(std::env::var_os("HOME").unwrap()).join(".config/xshell/skill_signers");
        assert_eq!(home.protected_paths(), [expected]);
    }

    #[test]
    fn enabled_skills_need_trusted_signers() {
        let config = crate::SkillsConfig {
            enabled: true,
            ..Default::default()
        };
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("allowed_signers"), "{error}");
        crate::SkillsConfig::default().validate().unwrap();
    }

    #[test]
    fn daemon_budgets_default_and_must_allow_one() {
        let config = SessionConfig::default();
        assert_eq!(config.max_sessions, DEFAULT_MAX_SESSIONS);
        assert_eq!(config.max_concurrent_turns, DEFAULT_MAX_CONCURRENT_TURNS);
        config.validate_budgets().unwrap();
        let zero = SessionConfig {
            max_concurrent_turns: 0,
            ..SessionConfig::default()
        };
        assert!(
            zero.validate_budgets()
                .unwrap_err()
                .to_string()
                .contains("max_concurrent_turns")
        );
    }

    #[test]
    fn session_activity_is_typed_and_reads_legacy_durable_values() {
        let activity = SessionActivity::InteractiveProcess {
            command: "emacs -nw notes.md".into(),
            attached: false,
        };
        let encoded = serde_json::to_string(&activity).unwrap();
        assert_eq!(
            serde_json::from_str::<SessionActivity>(&encoded).unwrap(),
            activity
        );
        assert_eq!(
            serde_json::from_str::<SessionActivity>("\"idle\"").unwrap(),
            SessionActivity::Idle
        );
        assert_eq!(
            serde_json::from_str::<SessionActivity>("\"waiting_approval\"").unwrap(),
            SessionActivity::AgentTurn {
                turn_id: String::new(),
                phase: AgentTurnPhase::WaitingApproval,
            }
        );
    }
}
