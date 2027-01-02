use crate::{
    ApprovalReply, AttachmentRole, EventBatch, ImageResource, MIN_SESSION_PROTOCOL_VERSION,
    ModelBinding, PtySize, PtyTicket, SESSION_PROTOCOL_VERSION, SessionCreation, SessionDescriptor,
    SessionSnapshot, ShellCompletionResult, TurnInput, ViewResource,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use xshell_core::ChatMessage;
use xshell_execution::ApprovalPolicy;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum ClientRequest {
    Open {
        /// The newest session protocol the client speaks.
        protocol_version: u32,
        /// The oldest it speaks. Absent from a client that speaks only
        /// `protocol_version`. The daemon answers with the newest version
        /// both speak, or refuses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_protocol_version: Option<u32>,
        client_version: String,
        /// The daemon's control token (F27). Without it the connection may
        /// only learn the daemon's identity, as a probe does; every other
        /// request is refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    List,
    Create {
        session: SessionCreation,
    },
    Attach {
        selector: String,
        role: AttachmentRole,
    },
    Switch {
        selector: String,
        role: AttachmentRole,
    },
    Update {
        session_id: String,
        model: ModelBinding,
        cwd: PathBuf,
        history: Vec<ChatMessage>,
    },
    Snapshot {
        session_id: String,
    },
    Submit {
        session_id: String,
        input: TurnInput,
        approval: ApprovalPolicy,
        /// The limits the client asks for. The daemon clamps them to its
        /// `max_limits`; absent means the built-in default profile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limits: Option<xshell_execution::TurnLimits>,
        /// An approval policy that can only restrict the daemon's own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<xshell_execution::PolicyConfig>,
    },
    Events {
        session_id: String,
        after_sequence: u64,
        wait_ms: u64,
    },
    /// Answer a call that is waiting for approval. Approving takes the
    /// turn's `approval_key`, which the daemon gave to the client that
    /// submitted the turn. Denying, or ending the turn, does not: any
    /// attached client may already cancel.
    Approve {
        session_id: String,
        reply: ApprovalReply,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_key: Option<String>,
    },
    Cancel {
        session_id: String,
        turn_id: String,
    },
    /// Hand `message` to the running turn: the engine adds it as a user
    /// message before its next step (docs/steering.md). Takes the turn's
    /// approval key, like approving a call: only the client that submitted
    /// the turn may steer it. Refused when the turn is not active or its
    /// model does not take messages mid-turn; the client then queues the
    /// message for the next turn.
    Steer {
        session_id: String,
        turn_id: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_key: Option<String>,
    },
    /// Where a turn is: the session running it, and its durable record once
    /// it has finished. Served to local clients only.
    LocateTurn {
        turn_id: String,
    },
    CompleteShell {
        session_id: String,
        line: String,
        cursor: usize,
    },
    ViewSource {
        session_id: String,
        path: PathBuf,
    },
    PtyStart {
        session_id: String,
        command: String,
        size: PtySize,
        terminal_type: Option<String>,
    },
    PtyAttach {
        session_id: String,
        after_offset: Option<u64>,
    },
    PtyClose {
        session_id: String,
    },
    PtyClaim {
        ticket: String,
    },
    Detach,
    Close {
        selector: Option<String>,
    },
    /// Give a session a new name. Only a client attached to it may, and no
    /// other session on the host may have the name.
    Rename {
        session_id: String,
        name: String,
    },
    /// Add an image to the session's store, for the client to attach to its
    /// next agent message. The daemon decodes and re-encodes it itself, so
    /// the dimensions it reports are its own, never the client's.
    UploadImage {
        session_id: String,
        /// The image file, base64-encoded. At most
        /// [`MAX_UPLOAD_IMAGE_BYTES`] once decoded.
        data: String,
        /// A short description, such as the file's name.
        label: String,
    },
    /// Store an image file that is on the session host, for a later
    /// `TurnInput::Agent`. `path` is resolved like a view resource:
    /// relative to the session's working directory.
    AttachImage {
        session_id: String,
        path: PathBuf,
    },
    /// Read an image file on the session host for the client to display.
    ViewImage {
        session_id: String,
        path: PathBuf,
    },
    /// Check the skill in a directory on the session host and say what
    /// installing it would do. Changes nothing. Local only, like the other
    /// skill requests (docs/signed-skills.md §5.1).
    SkillInspect {
        /// Absolute.
        path: PathBuf,
    },
    /// Install the skill in a directory on the session host and make it
    /// current for its name.
    SkillInstall {
        /// Absolute.
        path: PathBuf,
        /// The manifest hash the operator was shown by `SkillInspect`: if
        /// the directory now holds another skill, nothing is installed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<String>,
        /// Trust this skill's signer for its name from now on, in place of
        /// the signer it was first installed from.
        #[serde(default)]
        replace_signer: bool,
    },
    SkillList,
    /// Check installed skills in full: one, or all of them.
    SkillVerify {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Remove a skill, or one version of it (a prefix of its manifest hash).
    SkillRemove {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
}

/// Largest image file a client may upload: the store's per-image limit.
pub const MAX_UPLOAD_IMAGE_BYTES: u64 = xshell_execution::MAX_SOURCE_BYTES;

impl ClientRequest {
    /// The session a request names by its ID, if it names one. A request
    /// that names a session by selector (`Attach`, `Switch`, `Close`) or
    /// names none is `None`.
    ///
    /// Every variant is listed, so that a new request has to say which it
    /// is: the session host checks that the connection's account owns the
    /// session before it does anything with such a request.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Update { session_id, .. }
            | Self::Snapshot { session_id }
            | Self::Submit { session_id, .. }
            | Self::Events { session_id, .. }
            | Self::Approve { session_id, .. }
            | Self::Cancel { session_id, .. }
            | Self::Steer { session_id, .. }
            | Self::CompleteShell { session_id, .. }
            | Self::ViewSource { session_id, .. }
            | Self::PtyStart { session_id, .. }
            | Self::PtyAttach { session_id, .. }
            | Self::PtyClose { session_id }
            | Self::Rename { session_id, .. }
            | Self::UploadImage { session_id, .. }
            | Self::AttachImage { session_id, .. }
            | Self::ViewImage { session_id, .. } => Some(session_id),
            Self::Open { .. }
            | Self::List
            | Self::Create { .. }
            | Self::Attach { .. }
            | Self::Switch { .. }
            | Self::LocateTurn { .. }
            | Self::PtyClaim { .. }
            | Self::Detach
            | Self::Close { .. }
            | Self::SkillInspect { .. }
            | Self::SkillInstall { .. }
            | Self::SkillList
            | Self::SkillVerify { .. }
            | Self::SkillRemove { .. } => None,
        }
    }

    /// An open request without a token: enough to probe the daemon.
    pub fn open(client_version: impl Into<String>) -> Self {
        Self::Open {
            protocol_version: SESSION_PROTOCOL_VERSION,
            min_protocol_version: Some(MIN_SESSION_PROTOCOL_VERSION),
            client_version: client_version.into(),
            token: None,
        }
    }

    /// An open request carrying the daemon's control token.
    pub fn open_with_token(client_version: impl Into<String>, token: String) -> Self {
        Self::Open {
            protocol_version: SESSION_PROTOCOL_VERSION,
            min_protocol_version: Some(MIN_SESSION_PROTOCOL_VERSION),
            client_version: client_version.into(),
            token: Some(token),
        }
    }

    /// The session protocol version that introduced this request. The
    /// client does not send it to a daemon that agreed to an older one (see
    /// [`MIN_SESSION_PROTOCOL_VERSION`]).
    ///
    /// The match names every variant, so a new one does not compile until
    /// its version is given here. A new field on an existing request that an
    /// older daemon must not ignore belongs here too: return the field's
    /// version when the request sets it.
    pub fn since_protocol(&self) -> u32 {
        match self {
            // An older daemon would drop what it does not read: it would
            // create the session without its skills, run subagents on the
            // session's model, and speak Chat Completions without a
            // profile's OpenAI settings.
            Self::Create { session } => {
                let skills = (!session.skills.is_empty()).then_some(crate::SKILLS_PROTOCOL_VERSION);
                session
                    .model
                    .since_protocol()
                    .max(skills)
                    .unwrap_or(MIN_SESSION_PROTOCOL_VERSION)
            }
            Self::Update { model, .. } => model
                .since_protocol()
                .unwrap_or(MIN_SESSION_PROTOCOL_VERSION),
            Self::SkillInspect { .. }
            | Self::SkillInstall { .. }
            | Self::SkillList
            | Self::SkillVerify { .. }
            | Self::SkillRemove { .. } => crate::SKILLS_PROTOCOL_VERSION,
            Self::Rename { .. } => crate::RENAME_PROTOCOL_VERSION,
            Self::Steer { .. } => crate::STEER_PROTOCOL_VERSION,
            // An older daemon rejects a policy with a list it does not
            // know, which is the right answer but not a clear one.
            Self::Submit {
                policy: Some(policy),
                ..
            } if !policy.always_ask.is_empty() => crate::ALWAYS_ASK_PROTOCOL_VERSION,
            Self::Open { .. }
            | Self::List
            | Self::Attach { .. }
            | Self::Switch { .. }
            | Self::Snapshot { .. }
            | Self::Submit { .. }
            | Self::Events { .. }
            | Self::Approve { .. }
            | Self::Cancel { .. }
            | Self::LocateTurn { .. }
            | Self::CompleteShell { .. }
            | Self::ViewSource { .. }
            | Self::PtyStart { .. }
            | Self::PtyAttach { .. }
            | Self::PtyClose { .. }
            | Self::PtyClaim { .. }
            | Self::Detach
            | Self::Close { .. }
            | Self::UploadImage { .. }
            | Self::AttachImage { .. }
            | Self::ViewImage { .. } => MIN_SESSION_PROTOCOL_VERSION,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "response", rename_all = "snake_case")]
pub enum ServerResponse {
    Opened {
        protocol_version: u32,
        client_id: String,
        host_id: String,
        host_alias: String,
        user: String,
    },
    Catalog {
        sessions: Vec<SessionDescriptor>,
    },
    Created {
        session: SessionSnapshot,
    },
    Attached {
        session: SessionSnapshot,
        role: AttachmentRole,
    },
    Updated {
        session: SessionDescriptor,
    },
    Snapshot {
        session: SessionSnapshot,
    },
    /// The turn was started. `approval_key` is a fresh secret for this turn,
    /// sent only here: the daemon keeps a hash of it, and it must come back
    /// with any approval of the turn's calls.
    Accepted {
        turn_id: String,
        approval_key: String,
    },
    Events {
        batch: EventBatch,
    },
    ApprovalAccepted,
    CancellationAccepted,
    /// The message was handed to the running turn. The turn reports it with
    /// `ExecutionEvent::Steered` once the engine has taken it.
    SteeringAccepted,
    TurnLocated {
        location: crate::TurnLocation,
    },
    ShellCompletions {
        result: ShellCompletionResult,
    },
    ViewSource {
        resource: ViewResource,
    },
    ViewImage {
        resource: ImageResource,
    },
    PtyStarted {
        ticket: PtyTicket,
    },
    PtyAttached {
        ticket: PtyTicket,
    },
    PtyClosed,
    PtyClaimed,
    Detached {
        session_id: Option<String>,
    },
    Closed {
        session_id: String,
    },
    ImageStored {
        image: xshell_core::ImageRef,
    },
    SkillCandidate {
        candidate: xshell_skills::Candidate,
    },
    SkillInstalled {
        skill: xshell_skills::SkillSummary,
    },
    SkillList {
        skills: Vec<xshell_skills::Listed>,
    },
    SkillVerified {
        skills: Vec<xshell_skills::Checked>,
    },
    SkillRemoved {
        name: String,
        removed: Vec<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use crate::SUBAGENT_MODELS_PROTOCOL_VERSION;

    #[test]
    fn a_binding_with_subagent_models_is_not_sent_to_an_older_daemon() {
        let model = |subagents: Option<Box<crate::SubagentBindings>>| ModelBinding {
            profile_name: None,
            provider: "openai".into(),
            model: "m".into(),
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
            subagents,
        };
        let update = |subagents| ClientRequest::Update {
            session_id: "s".into(),
            model: model(subagents),
            cwd: "/".into(),
            history: Vec::new(),
        };
        let create = |subagents| ClientRequest::Create {
            session: SessionCreation {
                name: "n".into(),
                model: model(subagents),
                cwd: "/".into(),
                persistence: crate::PersistenceMode::Ephemeral,
                visibility: crate::Visibility::HostOnly,
                history: Vec::new(),
                tools: Default::default(),
                shell: Default::default(),
                skills: Vec::new(),
            },
        };
        let subagents = || Some(Box::new(crate::SubagentBindings::default()));
        assert_eq!(update(None).since_protocol(), MIN_SESSION_PROTOCOL_VERSION);
        assert_eq!(create(None).since_protocol(), MIN_SESSION_PROTOCOL_VERSION);
        assert_eq!(
            update(subagents()).since_protocol(),
            SUBAGENT_MODELS_PROTOCOL_VERSION
        );
        assert_eq!(
            create(subagents()).since_protocol(),
            SUBAGENT_MODELS_PROTOCOL_VERSION
        );
        // A binding with OpenAI settings needs a daemon that reads them,
        // whether it is the session's model or a subagent's.
        let mut reasoning = model(None);
        reasoning.openai.api = Some("responses".into());
        let with_openai = |model: ModelBinding| ClientRequest::Update {
            session_id: "s".into(),
            model,
            cwd: "/".into(),
            history: Vec::new(),
        };
        assert_eq!(
            with_openai(reasoning.clone()).since_protocol(),
            crate::OPENAI_SETTINGS_PROTOCOL_VERSION
        );
        let delegating = model(Some(Box::new(crate::SubagentBindings {
            default: Some(reasoning),
            inherit: None,
        })));
        assert_eq!(
            with_openai(delegating).since_protocol(),
            crate::OPENAI_SETTINGS_PROTOCOL_VERSION
        );
        // So does a binding with a think level, which an older daemon
        // would ignore; the newest field sets the version.
        let mut thinking = model(None);
        thinking.think = Some(xshell_core::ThinkLevel::Off);
        assert_eq!(
            with_openai(thinking.clone()).since_protocol(),
            crate::THINK_PROTOCOL_VERSION
        );
        assert!(
            crate::client::check_request_protocol(
                with_openai(thinking.clone()).since_protocol(),
                crate::THINK_PROTOCOL_VERSION - 1,
                "old-host"
            )
            .is_err()
        );
        thinking.openai.api = Some("responses".into());
        assert_eq!(
            create(Some(Box::new(crate::SubagentBindings {
                default: Some(thinking),
                inherit: None,
            })))
            .since_protocol(),
            crate::THINK_PROTOCOL_VERSION
        );
        // Unset, it is not sent at all.
        let json = serde_json::to_value(model(None)).unwrap();
        assert!(json.get("think").is_none(), "{json}");
        // The minimum has since passed this version (F27 raised it to 40),
        // so every peer now reads the field and the gate no longer refuses
        // anything.
        const { assert!(SUBAGENT_MODELS_PROTOCOL_VERSION <= MIN_SESSION_PROTOCOL_VERSION) };
    }

    use super::*;

    #[test]
    fn execution_requests_round_trip_as_tagged_json() {
        let request = ClientRequest::Submit {
            session_id: "session-1".into(),
            input: TurnInput::Agent {
                message: "hello".into(),
                images: Vec::new(),
            },
            approval: ApprovalPolicy::Ask,
            limits: None,
            policy: None,
        };
        let encoded = serde_json::to_string(&request).unwrap();
        assert!(encoded.contains("\"request\":\"submit\""));
        assert_eq!(
            serde_json::from_str::<ClientRequest>(&encoded).unwrap(),
            request
        );
    }

    #[test]
    fn pty_attach_round_trips() {
        let request = ClientRequest::PtyAttach {
            session_id: "session-1".into(),
            after_offset: Some(42),
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        assert_eq!(
            serde_json::from_slice::<ClientRequest>(&encoded).unwrap(),
            request
        );
    }
}
