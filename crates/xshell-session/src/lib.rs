mod audit;
mod client;
mod completion;
mod containment;
mod control_token;
mod credentials;
pub mod daemon;
mod execution;
mod executor;
mod model;
mod protocol;
mod pty;
mod pty_stream;
mod recap;
mod registry;
pub mod skills;
mod turns;
mod view;

pub use audit::{
    DaemonAudit, SessionAuditDescriptor, SessionAuditHandle, TerminalStreamPolicy, audit_approval,
    audit_compaction, audit_decision_basis, audit_image, audit_policy, audit_provided_tools,
    audit_tool_decision, audit_turn_started,
};
pub use client::{
    RemoteBootstrapAction, RemoteDaemonProbe, RemoteRepair, RemoteTarget, SessionClient,
    SessionHandshake,
};
pub use completion::complete_shell;
pub use containment::{
    IsolatedShell, MinimumContainment, SecretSource, ShellBounds, ShellContainment, ShellNetwork,
};
pub use control_token::{control_token_path, read_token, tokens_match, write_new_token};
pub use credentials::{
    ConfiguredModel, CredentialRoutes, credential_command_spec, default_model_base_url,
    parse_config_toml,
};
pub use execution::{ContextSource, DaemonPolicy, ExecutionCoordinator};
pub use executor::{ExecutorConfig, ExecutorFiles, ExecutorRunner, ManagedExecutor};
pub use model::{
    ALWAYS_ASK_PROTOCOL_VERSION, AccessMode, AgentTurnPhase, ApprovalReply, ApprovalUnauthorized,
    AttachmentRole, CapacityExhausted, DAEMON_PROBE_SCHEMA_VERSION, DEFAULT_MAX_CONCURRENT_TURNS,
    DEFAULT_MAX_SESSIONS, DaemonProbeReport, DaemonProbeStatus, EventBatch, ImageResource,
    MIN_SESSION_PROTOCOL_VERSION, ModelBinding, OPENAI_SETTINGS_PROTOCOL_VERSION, PersistenceMode,
    PtySize, PtyTicket, RENAME_PROTOCOL_VERSION, SESSION_PROTOCOL_VERSION, SKILLS_PROTOCOL_VERSION,
    STEER_PROTOCOL_VERSION, SUBAGENT_MODELS_PROTOCOL_VERSION, SensitivityAction, SensitivityClass,
    SessionActivity, SessionConfig, SessionCreation, SessionDescriptor, SessionEvent,
    SessionEventKind, SessionRecap, SessionSkill, SessionSnapshot, SessionStatus, SessionTools,
    ShellCompletionCandidate, ShellCompletionResult, SubagentBindings, THINK_PROTOCOL_VERSION,
    TurnAuditRef, TurnFailureReason, TurnInput, ViewResource, Visibility, negotiate_protocol,
    speaks_protocol,
};
pub use protocol::{ClientRequest, MAX_UPLOAD_IMAGE_BYTES, ServerResponse};
pub use pty::{PtyAudit, PtyClaim, PtyCoordinator, PtyReadResult};
pub use pty_stream::{
    ClientPtyFrame, PtyStreamClient, ServerPtyFrame, read_client_frame, read_server_frame,
    write_client_frame, write_server_frame,
};
pub use registry::SessionRegistry;
pub use skills::{DaemonSkills, LoadedTrust, SkillsConfig};
pub use turns::{
    MAX_RECORDED_ANSWER_BYTES, MAX_TURN_RECORDS, TurnLocation, TurnOutcome, TurnRecord, TurnStore,
};
pub use view::{
    ImageFile, load_image_file, load_image_file_through, load_view_resource,
    load_view_resource_through,
};
