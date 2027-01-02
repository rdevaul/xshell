use crate::audit::{AuditReceipt, DaemonAudit, SessionAuditDescriptor, SessionAuditHandle};
use crate::{
    AgentTurnPhase, ApprovalReply, CredentialRoutes, EventBatch, ModelBinding, SessionActivity,
    SessionEvent, SessionEventKind, SessionRegistry, SessionTools, TurnInput,
};
use crate::{
    SubagentBindings, TurnAuditRef, TurnFailureReason, TurnLocation, TurnOutcome, TurnRecord,
    TurnStore,
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use xshell_audit::AuditEvent;
use xshell_core::ToolCall;
use xshell_execution::{
    AdapterConfig, ApprovalAnswer, ApprovalDecision, ApprovalPolicy, ApprovalRules, ApprovalSource,
    Approver, BudgetExhausted, CancellationFlag, CompactionConfig, ContextProvider, ContextRequest,
    DelegatedTools, ExecutionEvent, GateReason, ModelBudget, Policy, SensitivePaths,
    SharedApprover, SubagentModel, SubagentModels, ToolRegistry, ToolSet, TurnBudget, TurnContext,
    TurnLimits, TurnObserver, TurnPolicy, TurnUsage, build_adapter, resolve_turn_context,
    run_agent_turn_with_budget, run_direct_shell_streaming_cancellable,
};
use xshell_platform::LockExt;

const MAX_JOURNAL_EVENTS: usize = 8_192;
const MAX_JOURNAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_EVENT_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct ExecutionCoordinator {
    inner: Arc<CoordinatorInner>,
}

struct CoordinatorInner {
    registry: Arc<Mutex<SessionRegistry>>,
    sessions: Mutex<HashMap<String, Arc<SessionExecution>>>,
    admission: Mutex<bool>,
    workers: Mutex<Vec<thread::JoinHandle<()>>>,
    /// Turns running across all sessions, against
    /// `DaemonPolicy::max_concurrent_turns`.
    running_turns: Arc<AtomicUsize>,
    /// Durable records of finished agent turns (H5); `None` if the records
    /// directory could not be opened.
    turns: Option<TurnStore>,
    audit: DaemonAudit,
    policy: DaemonPolicy,
}

/// What the daemon's operator decides for every turn, whatever a client asks.
#[derive(Debug, Clone)]
pub struct DaemonPolicy {
    pub max_approval: ApprovalPolicy,
    pub max_limits: TurnLimits,
    pub sensitive_paths: SensitivePaths,
    pub blocked_paths: SensitivePaths,
    pub rules: Policy,
    pub compaction: CompactionConfig,
    /// Tools that compiled-in providers add to every agent turn.
    pub tools: Arc<ToolRegistry>,
    /// Most turns running at once across all sessions.
    pub max_concurrent_turns: usize,
    /// The endpoints each provider credential may be sent to, from the
    /// daemon's own model profiles. A client's binding is held to these.
    pub credential_routes: CredentialRoutes,
    /// Supplies system-prompt text for each agent turn; `None` in the stock
    /// daemon.
    pub context: Option<ContextSource>,
    /// What sessions may ask for when they contain their shell commands.
    pub shell: crate::ShellBounds,
    /// The daemon's own files, which no session's roots or grants may
    /// expose: its state directory, configuration file, audit directory and
    /// control token.
    pub protected_paths: Vec<std::path::PathBuf>,
    /// The installed skills and who is trusted to sign them; `None` when
    /// skills are off.
    pub skills: Option<Arc<crate::DaemonSkills>>,
    /// How sessions' shell commands are started: by the daemon itself, or
    /// through an executor (docs/fabric-executor-design.md).
    pub runner: Arc<dyn xshell_execution::ShellRunner>,
    /// Who opens what sessions' read-only tools read: the daemon itself, or
    /// an executor.
    pub files: Arc<dyn xshell_execution::FileOpener>,
}

/// A compiled-in [`ContextProvider`], as the daemon's policy holds it.
#[derive(Clone)]
pub struct ContextSource(pub Arc<dyn ContextProvider>);

impl std::fmt::Debug for ContextSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ContextSource")
            .field(&self.0.name())
            .finish()
    }
}

/// Longest wait for a context provider before the turn fails. Generous for
/// a provider that reads files or searches a store, and bounded so a hung
/// one cannot hold a turn slot.
const CONTEXT_DEADLINE: Duration = Duration::from_secs(30);

impl Default for DaemonPolicy {
    fn default() -> Self {
        Self {
            max_approval: ApprovalPolicy::Ask,
            max_limits: TurnLimits::relaxed(),
            sensitive_paths: SensitivePaths::default(),
            blocked_paths: SensitivePaths::none(),
            rules: Policy::default(),
            compaction: CompactionConfig::default(),
            tools: ToolRegistry::empty(),
            max_concurrent_turns: crate::DEFAULT_MAX_CONCURRENT_TURNS,
            credential_routes: CredentialRoutes::default(),
            context: None,
            shell: crate::ShellBounds::default(),
            protected_paths: Vec::new(),
            skills: None,
            runner: Arc::new(xshell_execution::AmbientRunner),
            files: Arc::new(xshell_execution::DirectOpener),
        }
    }
}

struct SessionExecution {
    state: Mutex<ExecutionState>,
    /// Wakes synchronous waiters: client request threads blocked in
    /// `events()` long-polls.
    changed: Condvar,
    /// Wakes the asynchronous waiter: the turn task blocked in `approve()`
    /// waiting for a client decision. Separate from `changed` because a
    /// Condvar cannot be awaited from a future.
    approvals_ready: tokio::sync::Notify,
}

struct ExecutionState {
    events: VecDeque<SessionEvent>,
    event_bytes: usize,
    next_sequence: u64,
    active: Option<ActiveTurn>,
    approvals: HashMap<(String, String), ApprovalAnswer>,
    pending_approvals: HashSet<(String, String)>,
}

struct ActiveTurn {
    id: String,
    /// SHA-256 of the key that approving this turn's calls takes. The key
    /// itself went to the submitting client and is not kept.
    approval_key_hash: [u8; 32],
    cancellation: CancellationFlag,
    /// Whether the turn's model takes messages mid-turn; set once its
    /// adapter is built.
    steerable: bool,
    /// Messages the client sent to steer the turn, not yet taken by the
    /// engine (docs/steering.md).
    steering: Vec<String>,
    /// Held for as long as the turn is active: releasing the turn releases
    /// its place in the daemon-wide budget, on every path.
    _slot: TurnSlot,
}

/// One place in the daemon's concurrent-turn budget, given back when
/// dropped.
struct TurnSlot(Arc<AtomicUsize>);

impl TurnSlot {
    /// Take a place, unless `limit` turns are already running.
    fn acquire(running: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        running
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < limit).then_some(count + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(running)))
    }
}

impl Drop for TurnSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ExecutionCoordinator {
    pub fn new(registry: Arc<Mutex<SessionRegistry>>) -> Self {
        Self::with_policy(registry, DaemonAudit::default(), DaemonPolicy::default())
    }

    pub fn with_policy(
        registry: Arc<Mutex<SessionRegistry>>,
        audit: DaemonAudit,
        policy: DaemonPolicy,
    ) -> Self {
        let turns = match TurnStore::open(registry.lock_recover().state_directory()) {
            Ok(store) => Some(store),
            Err(error) => {
                eprintln!(
                    "xshelld warning: turn records are off; results will not survive a restart: {error:#}"
                );
                None
            }
        };
        Self {
            inner: Arc::new(CoordinatorInner {
                registry,
                sessions: Mutex::new(HashMap::new()),
                admission: Mutex::new(true),
                workers: Mutex::new(Vec::new()),
                running_turns: Arc::new(AtomicUsize::new(0)),
                turns,
                audit,
                policy,
            }),
        }
    }

    /// Who opens the files of this daemon's sessions: the daemon itself, or
    /// an executor.
    pub fn files(&self) -> Arc<dyn xshell_execution::FileOpener> {
        Arc::clone(&self.inner.policy.files)
    }

    pub fn max_approval(&self) -> ApprovalPolicy {
        self.inner.policy.max_approval
    }

    pub fn max_limits(&self) -> TurnLimits {
        self.inner.policy.max_limits
    }

    pub fn max_concurrent_turns(&self) -> usize {
        self.inner.policy.max_concurrent_turns
    }

    /// Turns running now across all sessions.
    pub fn running_turns(&self) -> usize {
        self.inner.running_turns.load(Ordering::Acquire)
    }

    /// The daemon's skills, if they are on.
    pub fn skills(&self) -> Option<&Arc<crate::DaemonSkills>> {
        self.inner.policy.skills.as_ref()
    }

    /// The tools providers add to every agent turn.
    pub fn tools(&self) -> &ToolRegistry {
        &self.inner.policy.tools
    }

    /// Refuse a model binding that would send one of this daemon's
    /// credentials somewhere its configuration does not send it. The binding
    /// is the client's; the credential and the decision where it may go are
    /// the daemon's. The models the binding names for subagents are held to
    /// the same rules.
    pub fn check_model_binding(&self, model: &ModelBinding) -> Result<()> {
        self.inner.policy.credential_routes.check(model)?;
        model
            .openai
            .validate()
            .map_err(|error| anyhow::anyhow!("invalid OpenAI settings: {error}"))?;
        for (role, binding) in model.subagents.iter().flat_map(|models| models.bindings()) {
            binding.openai.validate().map_err(|error| {
                anyhow::anyhow!("the {role} subagent model: invalid OpenAI settings: {error}")
            })?;
            if binding.subagents.is_some() {
                bail!(
                    "the {role} subagent model names subagent models of its own; subagents do not delegate"
                );
            }
            self.inner
                .policy
                .credential_routes
                .check(binding)
                .with_context(|| format!("the {role} subagent model"))?;
        }
        Ok(())
    }

    /// Refuse a session tool selection that names a tool this daemon does
    /// not offer, or names one twice, so a typo fails when the session is
    /// created instead of silently leaving the agent without the tool.
    pub fn check_session_tools(&self, tools: &SessionTools) -> Result<()> {
        let SessionTools::Only(names) = tools else {
            return Ok(());
        };
        let offered = self.toolset(&SessionTools::All);
        let mut seen = HashSet::new();
        for name in names {
            if offered.get(name).is_none() {
                bail!("this session host offers no tool named {name:?}");
            }
            if !seen.insert(name.as_str()) {
                bail!("tool {name:?} is listed twice");
            }
        }
        Ok(())
    }

    /// Check a session's requested shell containment against the operator's
    /// bounds and resolve its paths; `cwd` is the session's working
    /// directory, already canonical.
    ///
    /// An isolated shell is refused on a host with nothing to enforce it. A
    /// session must never be recorded as isolated while its commands would
    /// run with full authority.
    pub fn resolve_shell(
        &self,
        request: &crate::ShellContainment,
        cwd: &std::path::Path,
    ) -> Result<crate::ShellContainment> {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let resolved = crate::containment::resolve(
            request,
            &self.inner.policy.shell,
            cwd,
            &crate::containment::Host {
                home: home.as_deref(),
                protected: &self.inner.policy.protected_paths,
            },
        )?;
        if !resolved.is_ambient() {
            bail!(
                "this session host cannot enforce an isolated shell yet, so it will not \
create a session that asks for one"
            );
        }
        Ok(resolved)
    }

    /// The tools a session's agent turns are offered: every built-in and
    /// provided tool, narrowed by the session's selection.
    fn toolset(&self, tools: &SessionTools) -> ToolSet {
        let all = ToolSet::all().with_provided(Arc::clone(&self.inner.policy.tools));
        match tools {
            SessionTools::All => all,
            SessionTools::Only(names) => all.only(names),
        }
    }

    /// A session's tools, with `skill_read` exactly when it has skills:
    /// giving a session skills is what grants reading them.
    fn session_toolset(&self, descriptor: &crate::SessionDescriptor) -> ToolSet {
        let tools = self.toolset(&descriptor.tools);
        if descriptor.skills.is_empty() {
            tools.without_provided(crate::skills::SKILL_READ_TOOL)
        } else {
            tools.with_provided_tool(crate::skills::SKILL_READ_TOOL)
        }
    }

    /// The tool definitions a session's turns are offered, so a recap
    /// request can match the prompt the server has cached.
    pub(crate) fn session_tool_definitions(
        &self,
        descriptor: &crate::SessionDescriptor,
    ) -> Vec<xshell_core::ToolDefinition> {
        // As a turn offers them: no `view_image` for a model that does not
        // take images, since such a turn has no image store.
        let tools = self.session_toolset(descriptor);
        let tools = if descriptor.model.vision {
            tools
        } else {
            tools.without(xshell_execution::Tool::ViewImage)
        };
        tools.definitions()
    }

    /// What the running turn has done so far, as messages: the person's
    /// message, then the agent's responses and the tools it called. None
    /// when no turn is running.
    pub(crate) fn turn_progress(&self, session_id: &str) -> Option<Vec<xshell_core::ChatMessage>> {
        use xshell_core::ChatMessage;
        let batch = self.events(session_id, 0, 0);
        let turn = batch.active_turn_id?;
        let mut messages = Vec::new();
        let mut said = String::new();
        // The response still streaming, until its whole text arrives.
        let mut streaming = String::new();
        for event in batch
            .events
            .into_iter()
            .filter(|event| event.turn_id == turn)
        {
            match event.event {
                crate::SessionEventKind::Execution {
                    event: ExecutionEvent::TextDelta { text },
                } => streaming.push_str(&text),
                crate::SessionEventKind::TurnStarted {
                    input: crate::TurnInput::Agent { message, .. },
                    ..
                } => messages.push(ChatMessage::user(message)),
                crate::SessionEventKind::Execution {
                    event: ExecutionEvent::AgentResponse { content, .. },
                } => {
                    streaming.clear();
                    if !content.trim().is_empty() {
                        said.push_str(content.trim());
                        said.push_str("\n\n");
                    }
                }
                crate::SessionEventKind::Execution {
                    event: ExecutionEvent::ToolRequested { call },
                } => {
                    let arguments: String = call.arguments.to_string().chars().take(160).collect();
                    said.push_str(&format!("[called {} {arguments}]\n", call.name));
                }
                _ => {}
            }
        }
        said.push_str(streaming.trim());
        if !said.trim().is_empty() {
            let tail: String = said
                .chars()
                .rev()
                .take(8_000)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            messages.push(ChatMessage::assistant(format!(
                "(Work so far in the turn still running:)\n{tail}"
            )));
        }
        Some(messages)
    }

    /// Pin the skills a new session asks for (docs/signed-skills.md §6.1).
    /// `creation.tools` and `creation.shell` must already be checked.
    pub fn resolve_skills(
        &self,
        creation: &crate::SessionCreation,
    ) -> Result<Vec<crate::SessionSkill>> {
        if creation.skills.is_empty() {
            return Ok(Vec::new());
        }
        let Some(skills) = &self.inner.policy.skills else {
            bail!(
                "this session asks for skills, and skills are off on this session host \
                 (session_fabric.skills)"
            );
        };
        let agent_has_shell = self
            .toolset(&creation.tools)
            .contains(xshell_execution::Tool::RunShell);
        skills.resolve(
            &creation.skills,
            agent_has_shell,
            !creation.shell.is_ambient(),
        )
    }

    /// The text this turn's system prompt gains: the embedder's context,
    /// then the skills index. Each source is recorded in the audit log by
    /// its own hash before the model sees it.
    fn skills_context(&self, descriptor: &crate::SessionDescriptor) -> Result<Option<TurnContext>> {
        let Some(skills) = &self.inner.policy.skills else {
            return Ok(None);
        };
        match skills.index(&descriptor.skills)? {
            Some(index) => TurnContext::new(crate::skills::SKILLS_CONTEXT, index),
            None => Ok(None),
        }
    }

    pub fn audit(&self) -> &DaemonAudit {
        &self.inner.audit
    }

    fn audit_handle_for_snapshot(&self, snapshot: &crate::SessionSnapshot) -> SessionAuditHandle {
        let descriptor = &snapshot.descriptor;
        self.inner.audit.session(
            &descriptor.id,
            SessionAuditDescriptor {
                name: descriptor.name.clone(),
                host_id: descriptor.host_id.clone(),
                host_alias: descriptor.host_alias.clone(),
                user: descriptor.user.clone(),
            },
        )
    }

    /// Open or retrieve the daemon-owned audit stream for a session. PTY jobs
    /// use the same stream as agent and direct-shell turns so protocol clients
    /// cannot bypass execution-boundary auditing.
    pub fn audit_handle(&self, session_id: &str) -> Result<SessionAuditHandle> {
        let snapshot = self.inner.registry.lock_recover().snapshot(session_id)?;
        Ok(self.audit_handle_for_snapshot(&snapshot))
    }

    pub fn submit(
        &self,
        session_id: &str,
        input: TurnInput,
        requested_approval: ApprovalPolicy,
        requested_limits: Option<TurnLimits>,
        overlay: Option<Policy>,
    ) -> Result<SubmittedTurn> {
        if !*self.inner.admission.lock_recover() {
            bail!("session execution is shutting down");
        }
        self.reap_finished_workers();
        // The daemon executes; the daemon decides how much unattended
        // execution it permits. A client may ask for less, never more.
        let approval = requested_approval.clamp_to(self.inner.policy.max_approval);
        let requested_approval = (approval != requested_approval).then_some(requested_approval);
        // Limits work the same way: each one is lowered to the daemon's.
        let requested_limits = requested_limits.unwrap_or_default();
        let (limits, lowered) = requested_limits.clamp_to(self.inner.policy.max_limits);
        let requested_limits = lowered.then_some(requested_limits);
        let snapshot = self.inner.registry.lock_recover().snapshot(session_id)?;
        // Attached images must be this session's own, exactly as the daemon
        // ingested them, and only a model that takes images can see them.
        if let TurnInput::Agent { images, .. } = &input
            && !images.is_empty()
        {
            if !snapshot.descriptor.model.vision {
                bail!(
                    "this session's model is not configured for images; set `vision = true` \
on its model profile to attach images"
                );
            }
            self.inner
                .registry
                .lock_recover()
                .image_store(session_id)?
                .require_all(images)
                .context("the message attaches an image this session does not have")?;
        }
        let execution = self.session(session_id);
        let turn_id = Uuid::new_v4().to_string();
        // Two version-4 UUIDs: 244 random bits.
        let approval_key = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let cancellation = CancellationFlag::default();
        {
            let mut state = execution.state.lock_recover();
            if let Some(active) = &state.active {
                bail!("session already has active turn {}", active.id);
            }
            let limit = self.inner.policy.max_concurrent_turns;
            let Some(slot) = TurnSlot::acquire(&self.inner.running_turns, limit) else {
                return Err(crate::CapacityExhausted {
                    message: format!(
                        "this host is already running {limit} turns, its limit \
(session_fabric.max_concurrent_turns); try again when one finishes"
                    ),
                }
                .into());
            };
            state.approvals.clear();
            state.pending_approvals.clear();
            state.active = Some(ActiveTurn {
                id: turn_id.clone(),
                approval_key_hash: approval_key_hash(&approval_key),
                cancellation: cancellation.clone(),
                steerable: false,
                steering: Vec::new(),
                _slot: slot,
            });
        }
        // Record the input at the execution boundary before anything runs.
        // The active-turn reservation above makes this an accepted input, not
        // merely an attempted duplicate submission. With required auditing, a
        // failure here releases the reservation and refuses the turn outright.
        let audit = self.audit_handle_for_snapshot(&snapshot);
        let (route, text, images) = match &input {
            TurnInput::Agent { message, images } => (
                "agent",
                message.clone(),
                images.iter().map(crate::audit_image).collect(),
            ),
            TurnInput::Shell { command } => ("shell", format!("${command}"), Vec::new()),
        };
        // An agent runs only in a directory that is there (F33). A shell
        // command is still accepted, so `cd` can move the session.
        if matches!(input, TurnInput::Agent { .. })
            && let Err(error) = xshell_execution::validate_working_directory_through(
                self.inner.policy.files.as_ref(),
                &snapshot.descriptor.cwd,
            )
        {
            execution.finish(&turn_id);
            return Err(error.context(
                "the session's working directory is unavailable; restore it, or set another \
with `cd`",
            ));
        }
        let first_record = match audit.append_with_receipt(AuditEvent::Input {
            route: route.into(),
            text,
            images,
        }) {
            Ok(receipt) => receipt,
            Err(error) => {
                execution.finish(&turn_id);
                return Err(error);
            }
        };
        // An agent turn's authority is recorded before anything can run
        // under it: decisions later in the log are read against it.
        if matches!(input, TurnInput::Agent { .. }) {
            let rules = ApprovalRules {
                base: self.inner.policy.rules.clone(),
                overlay: overlay.clone(),
            };
            if let Err(error) = audit.append(crate::audit_turn_started(
                &turn_id,
                approval,
                requested_approval,
                &limits,
                requested_limits.as_ref(),
                &rules,
                &self.session_toolset(&snapshot.descriptor),
                &snapshot.descriptor.skills,
            )) {
                execution.finish(&turn_id);
                return Err(error);
            }
        }
        if let Err(error) = self.inner.registry.lock_recover().begin_execution(
            &snapshot.descriptor.id,
            &turn_id,
            route,
        ) {
            execution.finish(&turn_id);
            return Err(error).context("cannot persist accepted session operation");
        }
        execution.append(
            &turn_id,
            SessionEventKind::TurnStarted {
                input: input.clone(),
                approval,
                requested_approval,
                limits: matches!(input, TurnInput::Agent { .. }).then_some(limits),
                requested_limits: requested_limits
                    .filter(|_| matches!(input, TurnInput::Agent { .. })),
            },
        );

        let coordinator = self.clone();
        let session_id = session_id.to_owned();
        let marker_session_id = session_id.clone();
        let spawned_turn_id = turn_id.clone();
        let admission = self.inner.admission.lock_recover();
        if !*admission {
            self.inner
                .registry
                .lock_recover()
                .finish_execution(&snapshot.descriptor.id, &turn_id)?;
            execution.conclude(&turn_id, SessionEventKind::TurnCancelled);
            bail!("session execution is shutting down");
        }
        let worker = thread::Builder::new()
            .name(format!("xshell-turn-{}", &turn_id[..8]))
            .spawn(move || {
                coordinator.run_turn(
                    session_id,
                    spawned_turn_id,
                    input,
                    approval,
                    limits,
                    overlay,
                    snapshot,
                    cancellation,
                    audit,
                    first_record,
                );
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                let persistence = self
                    .inner
                    .registry
                    .lock_recover()
                    .finish_execution(&marker_session_id, &turn_id);
                execution.conclude(
                    &turn_id,
                    SessionEventKind::TurnFailed {
                        message: error.to_string(),
                        reason: None,
                    },
                );
                persistence.context("cannot clear unstarted session operation")?;
                return Err(error).context("cannot start session turn");
            }
        };
        self.inner.workers.lock_recover().push(worker);
        drop(admission);
        Ok(SubmittedTurn {
            turn_id,
            approval_key,
        })
    }

    pub fn stop_accepting_and_cancel(&self) {
        *self.inner.admission.lock_recover() = false;
        let sessions = self
            .inner
            .sessions
            .lock_recover()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for execution in sessions {
            if let Some(active) = &execution.state.lock_recover().active {
                active.cancellation.cancel();
                execution.changed.notify_all();
                execution.approvals_ready.notify_waiters();
            }
        }
    }

    pub fn wait_for_shutdown(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.reap_finished_workers();
            if self.inner.workers.lock_recover().is_empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn reap_finished_workers(&self) {
        let finished = {
            let mut workers = self.inner.workers.lock_recover();
            let mut pending = Vec::with_capacity(workers.len());
            let mut finished = Vec::new();
            for worker in workers.drain(..) {
                if worker.is_finished() {
                    finished.push(worker);
                } else {
                    pending.push(worker);
                }
            }
            *workers = pending;
            finished
        };
        for worker in finished {
            let _ = worker.join();
        }
    }

    pub fn events(&self, session_id: &str, after_sequence: u64, wait_ms: u64) -> EventBatch {
        let execution = self.session(session_id);
        execution.events(
            after_sequence,
            Duration::from_millis(wait_ms).min(MAX_EVENT_WAIT),
        )
    }

    /// Answer a waiting call. Approving takes the turn's approval key; a
    /// reply that denies or ends the turn may come without one, since any
    /// attached client may cancel. A wrong key is refused whatever the
    /// decision. A refused reply leaves the call waiting.
    pub fn approve(
        &self,
        session_id: &str,
        reply: ApprovalReply,
        approval_key: Option<&str>,
    ) -> Result<()> {
        let execution = self.session(session_id);
        let mut state = execution.state.lock_recover();
        let Some(active) = state
            .active
            .as_ref()
            .filter(|turn| turn.id == reply.turn_id)
        else {
            bail!("turn is no longer active");
        };
        let authorized = match approval_key {
            Some(key) => hashes_match(&approval_key_hash(key), &active.approval_key_hash),
            None => reply.decision != ApprovalDecision::Approve,
        };
        if !authorized {
            return Err(crate::ApprovalUnauthorized.into());
        }
        // The client says who answered. Its claim is checked before the
        // prompt is consumed, so a rejected reply leaves the call waiting.
        let source = validated_source(reply.decision, reply.source)?;
        let key = (reply.turn_id, reply.call_id);
        if !state.pending_approvals.remove(&key) {
            bail!("tool call is not waiting for approval");
        }
        state
            .approvals
            .insert(key, ApprovalAnswer::new(reply.decision, source));
        execution.changed.notify_all();
        execution.approvals_ready.notify_waiters();
        Ok(())
    }

    /// Hand `message` to the running turn `turn_id`, for the engine to add
    /// before its next step. Takes the turn's approval key: only the client
    /// that submitted the turn steers it. Refused when the turn is not
    /// active, or its model does not take messages mid-turn.
    pub fn steer(
        &self,
        session_id: &str,
        turn_id: &str,
        message: String,
        approval_key: Option<&str>,
    ) -> Result<()> {
        if message.trim().is_empty() {
            bail!("an empty message steers nothing");
        }
        let execution = self.session(session_id);
        let mut state = execution.state.lock_recover();
        let Some(active) = state.active.as_mut().filter(|turn| turn.id == turn_id) else {
            bail!("turn is no longer active");
        };
        let authorized = approval_key
            .is_some_and(|key| hashes_match(&approval_key_hash(key), &active.approval_key_hash));
        if !authorized {
            bail!("only the client that started this turn can steer it");
        }
        if !active.steerable {
            bail!("this model does not take messages during a turn");
        }
        if active.cancellation.is_cancelled() {
            bail!("the turn is being cancelled");
        }
        active.steering.push(message);
        Ok(())
    }

    pub fn cancel(&self, session_id: &str, turn_id: &str) -> Result<()> {
        let execution = self.session(session_id);
        let state = execution.state.lock_recover();
        let active = state
            .active
            .as_ref()
            .context("session has no active turn")?;
        if active.id != turn_id {
            bail!("turn {turn_id:?} is not active");
        }
        active.cancellation.cancel();
        execution.changed.notify_all();
        Ok(())
    }

    pub fn cancel_and_remove(&self, session_id: &str) {
        let execution = self.inner.sessions.lock_recover().remove(session_id);
        if let Some(execution) = execution
            && let Some(active) = &execution.state.lock_recover().active
        {
            active.cancellation.cancel();
            execution.changed.notify_all();
        }
    }

    /// Where `turn_id` is: the session running it, and its durable record
    /// once it has finished. Fails for a turn this daemon does not know.
    pub fn locate_turn(&self, turn_id: &str) -> Result<TurnLocation> {
        let active_session_id = self
            .inner
            .sessions
            .lock_recover()
            .iter()
            .find(|(_, execution)| {
                execution
                    .state
                    .lock_recover()
                    .active
                    .as_ref()
                    .is_some_and(|turn| turn.id == turn_id)
            })
            .map(|(session_id, _)| session_id.clone());
        let record = match &self.inner.turns {
            Some(turns) => turns.get(turn_id)?,
            None => None,
        };
        if active_session_id.is_none() && record.is_none() {
            bail!(
                "unknown turn {turn_id:?}; its record may have been removed, or it never ran here"
            );
        }
        Ok(TurnLocation {
            turn_id: turn_id.to_owned(),
            active_session_id,
            record,
        })
    }

    pub fn active_turn(&self, session_id: &str) -> Option<String> {
        self.session(session_id)
            .state
            .lock_recover()
            .active
            .as_ref()
            .map(|turn| turn.id.clone())
    }

    pub fn activity(&self, session_id: &str) -> SessionActivity {
        let execution = self.session(session_id);
        let state = execution.state.lock_recover();
        let Some(active) = &state.active else {
            return SessionActivity::Idle;
        };
        if active.cancellation.is_cancelled() {
            SessionActivity::AgentTurn {
                turn_id: active.id.clone(),
                phase: AgentTurnPhase::Stopping,
            }
        } else if state.pending_approvals.is_empty() {
            SessionActivity::AgentTurn {
                turn_id: active.id.clone(),
                phase: AgentTurnPhase::Running,
            }
        } else {
            SessionActivity::AgentTurn {
                turn_id: active.id.clone(),
                phase: AgentTurnPhase::WaitingApproval,
            }
        }
    }

    fn session(&self, session_id: &str) -> Arc<SessionExecution> {
        self.inner
            .sessions
            .lock_recover()
            .entry(session_id.to_owned())
            .or_insert_with(|| Arc::new(SessionExecution::new()))
            .clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn run_turn(
        &self,
        session_id: String,
        turn_id: String,
        input: TurnInput,
        approval: ApprovalPolicy,
        limits: TurnLimits,
        overlay: Option<Policy>,
        mut snapshot: crate::SessionSnapshot,
        cancellation: CancellationFlag,
        audit: SessionAuditHandle,
        first_record: Option<AuditReceipt>,
    ) {
        let execution = self.session(&session_id);
        let agent_turn = matches!(input, TurnInput::Agent { .. });
        let budget = TurnBudget::new(limits);
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                execution.conclude(
                    &turn_id,
                    SessionEventKind::TurnFailed {
                        message: error.to_string(),
                        reason: None,
                    },
                );
                return;
            }
        };
        let mut observer = DaemonObserver {
            turn_id: turn_id.clone(),
            execution: Arc::clone(&execution),
            cancellation: cancellation.clone(),
            audit: audit.clone(),
            audit_failure: None,
            answer: String::new(),
            tool_calls: 0,
            approvals_denied: 0,
        };
        let session_name = snapshot.descriptor.name.clone();
        // An ephemeral session promises to leave nothing behind when it
        // ends, and nobody can wait on its turns afterwards, so its turns
        // get no durable record.
        let keep_record = snapshot.descriptor.persistence != crate::PersistenceMode::Ephemeral;
        // The session's provider credential stays out of every shell, a
        // direct `$` command included, even before its first agent turn.
        let model = &snapshot.descriptor.model;
        let subagent_models = model.subagents.iter().flat_map(|models| models.bindings());
        for binding in std::iter::once(model).chain(subagent_models.map(|(_, binding)| binding)) {
            if let Some(variable) = &binding.api_key_env {
                xshell_execution::protect_credential_variable(variable);
            }
        }
        let result = runtime.block_on(async {
            match input {
                TurnInput::Agent { message, images } => {
                    let model = &snapshot.descriptor.model;
                    // Checked again here, not only on create and update: a
                    // session restored from disk carries the binding it was
                    // saved with, and the configuration may have changed.
                    self.check_model_binding(model)?;
                    // This host's own command for the binding's profile;
                    // `check_model_binding` just confirmed the profile,
                    // provider and endpoint.
                    let mut agent = build_adapter(&adapter_config(
                        model,
                        &self.inner.policy.credential_routes,
                    ))?;
                    if let Some(active) = execution
                        .state
                        .lock_recover()
                        .active
                        .as_mut()
                        .filter(|active| active.id == turn_id)
                    {
                        active.steerable = agent.supports_steering();
                    }
                    // Built before anything else runs in the turn, and
                    // recorded before the model sees it. A provider that
                    // fails here fails the turn: an agent without its
                    // context should not act.
                    let context = match &self.inner.policy.context {
                        Some(ContextSource(provider)) => {
                            resolve_turn_context(
                                Arc::clone(provider),
                                ContextRequest {
                                    session_id: session_id.clone(),
                                    session_name: snapshot.descriptor.name.clone(),
                                    turn_id: turn_id.clone(),
                                    cwd: snapshot.descriptor.cwd.clone(),
                                    message: message.clone(),
                                    cancellation: cancellation.clone(),
                                },
                                CONTEXT_DEADLINE,
                            )
                            .await?
                        }
                        None => None,
                    };
                    let skills_index = self.skills_context(&snapshot.descriptor)?;
                    for context in context.iter().chain(&skills_index) {
                        audit.append(AuditEvent::TurnContext {
                            turn_id: turn_id.clone(),
                            provider: context.provider().to_owned(),
                            sha256: context.sha256().to_owned(),
                            bytes: context.bytes() as u64,
                        })?;
                    }
                    // In a fixed order: the embedder's context, then the
                    // skills index.
                    let context = match (context, skills_index) {
                        (Some(context), Some(index)) => TurnContext::new(
                            context.provider(),
                            format!("{}\n\n{}", context.text(), index.text()),
                        )?,
                        (context, index) => context.or(index),
                    };
                    let context_bytes = context.as_ref().map_or(0, TurnContext::bytes);
                    let mut policy = TurnPolicy::new(approval)
                        .with_context(context)
                        .with_tools(self.session_toolset(&snapshot.descriptor))
                        .with_session_id(session_id.clone())
                        .with_limits(limits)
                        .with_rules(ApprovalRules {
                            base: self.inner.policy.rules.clone(),
                            overlay,
                        })
                        .with_sensitive_paths(self.inner.policy.sensitive_paths.clone())
                        .with_blocked_paths(self.inner.policy.blocked_paths.clone())
                        .with_compaction(
                            &self
                                .inner
                                .policy
                                .compaction
                                .for_model(ModelBudget {
                                    max_history_bytes: model.max_history_bytes,
                                    context_tokens: model.context_tokens,
                                    reserve_output_tokens: model.reserve_output_tokens,
                                })
                                .unless_server_compacts(model.anthropic.compacts_on_server())
                                // The context rides on every request outside
                                // the history, so the history gets less room.
                                .reserving(context_bytes),
                        )
                        .with_message_images(images);
                    policy = policy.with_files(Arc::clone(&self.inner.policy.files));
                    let runner = Arc::clone(&self.inner.policy.runner);
                    policy = policy.with_shell(match &self.inner.policy.skills {
                        // A command that names a skill's directory runs only
                        // if the skill still matches what was signed.
                        Some(skills) => crate::skills::SkillShell::wrap(
                            runner,
                            skills,
                            &snapshot.descriptor.skills,
                        ),
                        None => runner,
                    });
                    // Subagents that run at the same time each need an
                    // adapter of their own for the session's model.
                    let parent_model = adapter_config(model, &self.inner.policy.credential_routes);
                    policy =
                        policy.with_model_factory(Arc::new(move || build_adapter(&parent_model)));
                    if let Some(models) = &model.subagents {
                        policy = policy.with_subagent_models(Arc::new(DaemonSubagentModels {
                            bindings: (**models).clone(),
                            routes: self.inner.policy.credential_routes.clone(),
                            compaction: self.inner.policy.compaction.clone(),
                        }));
                    }
                    // The session's own store: a turn can only show its model
                    // images stored for this session.
                    if model.vision {
                        match self.inner.registry.lock_recover().image_store(&session_id) {
                            Ok(store) => policy = policy.with_images(Arc::new(store)),
                            Err(error) => eprintln!(
                                "xshelld warning: session {session_id}: cannot open its image \
store, so images are sent as placeholders: {error:#}"
                            ),
                        }
                    }
                    let outcome = run_agent_turn_with_budget(
                        agent.as_mut(),
                        &mut snapshot.history,
                        message,
                        &snapshot.descriptor.cwd,
                        &policy,
                        &budget,
                        &mut observer,
                    )
                    .await;
                    if let Err(error) = &outcome {
                        let _ = audit.append(AuditEvent::AgentError {
                            message: format!("{error:#}"),
                        });
                    }
                    outcome
                }
                TurnInput::Shell { command } => {
                    let shell_result = run_direct_shell_streaming_cancellable(
                        &command,
                        &snapshot.descriptor.cwd,
                        cancellation.clone(),
                        |stream, text| {
                            execution.append(
                                &turn_id,
                                SessionEventKind::ShellOutput {
                                    stream: stream.into(),
                                    text,
                                },
                            )
                        },
                    )
                    .await;
                    let result = match shell_result {
                        Ok(result) => result,
                        Err(error) => {
                            audit.append(AuditEvent::ShellFinished {
                                command: command.clone(),
                                outcome: format!("error: {error:#}"),
                                cwd: snapshot.descriptor.cwd.display().to_string(),
                            })?;
                            return Err(error);
                        }
                    };
                    if result.cwd != snapshot.descriptor.cwd {
                        snapshot.descriptor.cwd = result.cwd.clone();
                        audit.append(AuditEvent::WorkingDirectoryChanged {
                            cwd: result.cwd.display().to_string(),
                        })?;
                        execution.append(
                            &turn_id,
                            SessionEventKind::WorkingDirectoryChanged { cwd: result.cwd },
                        );
                    }
                    audit.append(AuditEvent::ShellFinished {
                        command: command.clone(),
                        outcome: result.status.clone(),
                        cwd: snapshot.descriptor.cwd.display().to_string(),
                    })?;
                    execution.append(
                        &turn_id,
                        SessionEventKind::ShellFinished {
                            command,
                            status: result.status,
                        },
                    );
                    Ok(())
                }
            }
        });

        // A required-audit failure inside the observer cancels the turn so
        // no further tool runs without a record. Report it as a failure, not
        // a user cancellation.
        let audit_failure = observer.audit_failure.take();
        let persistence = self.inner.registry.lock_recover().update_execution_state(
            &session_id,
            snapshot.descriptor.cwd,
            snapshot.history,
        );
        let terminal = if let Err(error) = persistence {
            SessionEventKind::TurnFailed {
                message: format!("cannot persist terminal turn state: {error:#}"),
                reason: None,
            }
        } else if let Some(error) = audit_failure {
            SessionEventKind::TurnFailed {
                message: format!("{error:#}"),
                reason: Some(TurnFailureReason::AuditUnavailable),
            }
        } else if cancellation.is_cancelled() {
            SessionEventKind::TurnCancelled
        } else if let Err(error) = result {
            let budget = error
                .chain()
                .any(|cause| cause.downcast_ref::<BudgetExhausted>().is_some());
            SessionEventKind::TurnFailed {
                message: format!("{error:#}"),
                reason: budget.then_some(TurnFailureReason::BudgetExhausted),
            }
        } else {
            SessionEventKind::TurnCompleted
        };
        if agent_turn {
            let usage = budget.usage();
            let audit_ref = record_turn_finished(&audit, &turn_id, &terminal, &usage).map(|last| {
                TurnAuditRef {
                    first_sequence: first_record
                        .filter(|first| first.audit_session_id == last.audit_session_id)
                        .map(|first| first.sequence),
                    audit_session_id: last.audit_session_id,
                    last_sequence: last.sequence,
                    record_hash: last.record_hash,
                }
            });
            // The durable record is written before the turn is released, so
            // a client that sees the end can look the turn up at once.
            if let Some(turns) = self.inner.turns.as_ref().filter(|_| keep_record) {
                let (outcome, reason, message) = match &terminal {
                    SessionEventKind::TurnCompleted => (TurnOutcome::Completed, None, None),
                    SessionEventKind::TurnCancelled => (TurnOutcome::Cancelled, None, None),
                    SessionEventKind::TurnFailed { message, reason } => {
                        (TurnOutcome::Failed, *reason, Some(message.clone()))
                    }
                    _ => (TurnOutcome::Failed, None, None),
                };
                let record = TurnRecord {
                    turn_id: turn_id.clone(),
                    session_id: session_id.clone(),
                    session_name,
                    finished_at_unix_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |elapsed| {
                            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                        }),
                    outcome,
                    reason,
                    message,
                    answer: std::mem::take(&mut observer.answer),
                    tool_calls: observer.tool_calls,
                    approvals_denied: observer.approvals_denied,
                    usage: Some(usage),
                    audit: audit_ref.clone(),
                };
                if let Err(error) = turns.record(&record) {
                    eprintln!(
                        "xshelld warning: turn {turn_id} will not be reported after a restart: {error:#}"
                    );
                }
            }
            execution.append(
                &turn_id,
                SessionEventKind::TurnSummary {
                    usage: Some(usage),
                    audit: audit_ref,
                },
            );
        }
        execution.conclude(&turn_id, terminal);
    }
}

impl SessionExecution {
    fn new() -> Self {
        Self {
            state: Mutex::new(ExecutionState {
                events: VecDeque::new(),
                event_bytes: 0,
                next_sequence: 1,
                active: None,
                approvals: HashMap::new(),
                pending_approvals: HashSet::new(),
            }),
            changed: Condvar::new(),
            approvals_ready: tokio::sync::Notify::new(),
        }
    }

    fn append(&self, turn_id: &str, event: SessionEventKind) {
        let mut state = self.state.lock_recover();
        append_locked(&mut state, turn_id, event);
        self.changed.notify_all();
    }

    /// Record a turn's terminal event and release the turn in one step, so a
    /// client that sees the event can immediately start the next operation.
    fn conclude(&self, turn_id: &str, event: SessionEventKind) {
        let mut state = self.state.lock_recover();
        append_locked(&mut state, turn_id, event);
        finish_locked(&mut state, turn_id);
        self.changed.notify_all();
    }

    fn events(&self, after_sequence: u64, wait: Duration) -> EventBatch {
        let deadline = Instant::now() + wait;
        let mut state = self.state.lock_recover();
        while !state
            .events
            .iter()
            .any(|event| event.sequence > after_sequence)
            && state.active.is_some()
            && Instant::now() < deadline
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let waited = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = waited.0;
            if waited.1.timed_out() {
                break;
            }
        }
        let first_sequence = state.events.front().map(|event| event.sequence);
        EventBatch {
            events: state
                .events
                .iter()
                .filter(|event| event.sequence > after_sequence)
                .cloned()
                .collect(),
            truncated_before: first_sequence
                .filter(|first| after_sequence.saturating_add(1) < *first),
            next_sequence: state.next_sequence,
            active_turn_id: state.active.as_ref().map(|turn| turn.id.clone()),
        }
    }

    fn finish(&self, turn_id: &str) {
        let mut state = self.state.lock_recover();
        finish_locked(&mut state, turn_id);
        self.changed.notify_all();
    }
}

struct DaemonObserver {
    turn_id: String,
    execution: Arc<SessionExecution>,
    cancellation: CancellationFlag,
    audit: SessionAuditHandle,
    audit_failure: Option<anyhow::Error>,
    /// The main agent's last non-empty response, for the turn record.
    answer: String,
    /// Tool calls requested by any agent in the turn.
    tool_calls: usize,
    /// Prompted calls that were denied.
    approvals_denied: usize,
}

impl DaemonObserver {
    /// Keep what the turn record reports: the answer, and counts the client
    /// would otherwise compute from the events.
    fn tally(&mut self, event: &ExecutionEvent) {
        if let ExecutionEvent::AgentResponse { content, .. } = event
            && !content.trim().is_empty()
        {
            self.answer.clone_from(content);
        }
        match event.innermost() {
            ExecutionEvent::ToolRequested { .. } => self.tool_calls += 1,
            ExecutionEvent::ToolDecision {
                decision,
                approval: Some(_),
                ..
            } if *decision != ApprovalDecision::Approve => self.approvals_denied += 1,
            _ => {}
        }
    }

    fn audit(&mut self, event: AuditEvent) {
        if self.audit_failure.is_some() {
            return;
        }
        if let Err(error) = self.audit.append(event) {
            // Stop the turn at the next cancellation check so that no tool
            // executes without an audit record.
            self.audit_failure = Some(error);
            self.cancellation.cancel();
        }
    }
}

#[async_trait]
impl TurnObserver for DaemonObserver {
    fn emit(&mut self, event: ExecutionEvent) {
        self.audit_execution(&event);
        self.tally(&event);
        // A subagent's approval is registered under its scoped call id, the
        // same id the client replies with.
        if let ExecutionEvent::ApprovalRequested { call, .. } = event.innermost() {
            self.execution
                .state
                .lock_recover()
                .pending_approvals
                .insert((self.turn_id.clone(), call.id.clone()));
        }
        self.execution
            .append(&self.turn_id, SessionEventKind::Execution { event });
    }

    fn cancellation(&self) -> CancellationFlag {
        self.cancellation.clone()
    }

    fn take_steering(&mut self) -> Vec<String> {
        self.execution
            .state
            .lock_recover()
            .active
            .as_mut()
            .filter(|active| active.id == self.turn_id)
            .map(|active| std::mem::take(&mut active.steering))
            .unwrap_or_default()
    }

    async fn approve(&mut self, call: &ToolCall, reason: GateReason) -> ApprovalAnswer {
        self.approver().approve(call, reason).await
    }

    fn shared_approver(&self) -> Option<Arc<dyn SharedApprover>> {
        Some(Arc::new(self.approver()))
    }
}

/// Waits for a client's answer to a turn's prompt. It needs no observer, so
/// subagents that run at the same time keep emitting while one waits.
struct DaemonApprover {
    turn_id: String,
    execution: Arc<SessionExecution>,
    cancellation: CancellationFlag,
}

#[async_trait]
impl SharedApprover for DaemonApprover {
    async fn approve(&self, call: &ToolCall, _reason: GateReason) -> ApprovalAnswer {
        let key = (self.turn_id.clone(), call.id.clone());
        loop {
            if self.cancellation.is_cancelled() {
                return ApprovalAnswer::cancelled();
            }
            // Register for the wake-up before checking, so a reply that
            // arrives between the check and the await is not missed.
            let notified = self.execution.approvals_ready.notified();
            if let Some(answer) = self.execution.state.lock_recover().approvals.remove(&key) {
                return answer;
            }
            tokio::select! {
                () = notified => {}
                () = self.cancellation.wait() => {}
            }
        }
    }
}

impl DaemonObserver {
    fn approver(&self) -> DaemonApprover {
        DaemonApprover {
            turn_id: self.turn_id.clone(),
            execution: Arc::clone(&self.execution),
            cancellation: self.cancellation.clone(),
        }
    }

    /// Record `event` at the execution boundary. A subagent's events are
    /// recorded like the parent's, between its `SubagentStarted` and
    /// `SubagentFinished` records, each naming the subagent: by its scoped
    /// call id, or by its `agent` field. Subagents can run at the same time,
    /// so their records interleave.
    fn audit_execution(&mut self, event: &ExecutionEvent) {
        if let Some(record) = audit_record(event) {
            self.audit(record);
        }
    }
}

/// The audit record for an execution event, if it has one.
fn audit_record(event: &ExecutionEvent) -> Option<AuditEvent> {
    let mut agent = None;
    let mut event = event;
    while let ExecutionEvent::Subagent {
        agent: inner_agent,
        event: inner,
    } = event
    {
        agent = Some(inner_agent.clone());
        event = inner;
    }
    match event {
        ExecutionEvent::TextDelta { .. }
        | ExecutionEvent::ApprovalRequested { .. }
        | ExecutionEvent::WaitingForJobs { .. } => None,
        ExecutionEvent::AgentResponse {
            content,
            tool_call_count,
            partial,
            reasoning,
            finish_reason,
            usage,
        } => Some(AuditEvent::AgentResponse {
            content: content.clone(),
            tool_call_count: *tool_call_count,
            partial: *partial,
            reasoning: reasoning.clone(),
            finish_reason: finish_reason.clone(),
            usage: usage.map(Into::into),
            agent,
        }),
        ExecutionEvent::AutoContinued { reason, prompt } => Some(AuditEvent::AutoContinued {
            reason: reason.clone(),
            prompt: prompt.clone(),
            agent,
        }),
        ExecutionEvent::ToolRequested { call } => Some(AuditEvent::ToolRequested {
            call_id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        }),
        ExecutionEvent::ToolDecision {
            call_id,
            decision,
            basis,
            approval,
        } => Some(crate::audit_tool_decision(
            call_id,
            match decision {
                ApprovalDecision::Approve => "approve",
                ApprovalDecision::Deny => "deny",
                ApprovalDecision::AbortTurn => "abort_turn",
            },
            basis.as_ref(),
            approval.as_ref(),
        )),
        ExecutionEvent::ToolSkipped { call_id, .. } => Some(crate::audit_tool_decision(
            call_id,
            "skipped_after_abort",
            None,
            None,
        )),
        ExecutionEvent::ToolResult {
            call_id,
            name,
            result,
            outcome,
            images,
        } => Some(AuditEvent::ToolResult {
            call_id: call_id.clone(),
            name: name.clone(),
            result: result.clone(),
            outcome: outcome.map(|outcome| outcome.as_str().to_owned()),
            images: images.iter().map(crate::audit_image).collect(),
        }),
        ExecutionEvent::TurnAborted => None,
        ExecutionEvent::HistoryCompacted { report } => {
            Some(crate::audit_compaction(report).with_agent(agent))
        }
        // Not audited: a retry changes no state and grants nothing.
        ExecutionEvent::ProviderRetry { .. } => None,
        ExecutionEvent::CredentialRefreshed { profile, reason } => {
            Some(AuditEvent::CredentialRefreshed {
                profile: profile.clone(),
                reason: reason.clone(),
                agent,
            })
        }
        ExecutionEvent::SubagentStarted {
            agent,
            task,
            tools,
            model,
        } => Some(AuditEvent::SubagentStarted {
            agent: agent.clone(),
            task: task.clone(),
            tools: tools.clone(),
            model: model.clone(),
        }),
        // Removed above.
        ExecutionEvent::Subagent { .. } => None,
        // Recorded as input, as the turn's own message was.
        ExecutionEvent::Steered { message } => Some(AuditEvent::Input {
            route: "steer".into(),
            text: message.clone(),
            images: Vec::new(),
        }),
        ExecutionEvent::SubagentFinished {
            agent,
            outcome,
            message,
        } => Some(AuditEvent::SubagentFinished {
            agent: agent.clone(),
            outcome: outcome.clone(),
            message: message.clone(),
        }),
    }
}

fn timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn append_locked(state: &mut ExecutionState, turn_id: &str, event: SessionEventKind) {
    let sequence = state.next_sequence;
    state.next_sequence = state.next_sequence.saturating_add(1);
    let record = SessionEvent {
        sequence,
        turn_id: turn_id.to_owned(),
        timestamp_unix_ms: timestamp_ms(),
        event,
    };
    state.event_bytes = state
        .event_bytes
        .saturating_add(serde_json::to_vec(&record).map_or(0, |encoded| encoded.len()));
    state.events.push_back(record);
    while state.events.len() > MAX_JOURNAL_EVENTS || state.event_bytes > MAX_JOURNAL_BYTES {
        if let Some(removed) = state.events.pop_front() {
            state.event_bytes = state
                .event_bytes
                .saturating_sub(serde_json::to_vec(&removed).map_or(0, |encoded| encoded.len()));
        }
    }
}

fn finish_locked(state: &mut ExecutionState, turn_id: &str) {
    if state.active.as_ref().map(|turn| turn.id.as_str()) == Some(turn_id) {
        state.active = None;
    }
    state
        .pending_approvals
        .retain(|(pending_turn, _)| pending_turn != turn_id);
    state
        .approvals
        .retain(|(pending_turn, _), _| pending_turn != turn_id);
}

/// The adapter settings for `model`, with this host's credential command
/// for it when it asks for one.
pub(crate) fn adapter_config(model: &ModelBinding, routes: &CredentialRoutes) -> AdapterConfig {
    AdapterConfig {
        provider: model.provider.clone(),
        model: model.model.clone(),
        base_url: model.base_url.clone(),
        api_key_env: model.api_key_env.clone(),
        api_key_command: routes.command(model),
        vision: model.vision,
        max_images: model.max_images,
        context_tokens: model.context_tokens,
        anthropic: model.anthropic.clone(),
        openai: model.openai.clone(),
        think: model.think,
    }
}

/// A session's subagent models, built by the daemon that holds the
/// credentials. The bindings were checked against this host's credential
/// routes when the session was created or updated, and again when the turn
/// started.
struct DaemonSubagentModels {
    bindings: SubagentBindings,
    routes: CredentialRoutes,
    compaction: CompactionConfig,
}

impl SubagentModels for DaemonSubagentModels {
    fn model_for(&self, tools: DelegatedTools) -> Result<Option<SubagentModel>> {
        let Some(binding) = self.bindings.for_tools(tools) else {
            return Ok(None);
        };
        let adapter = build_adapter(&adapter_config(binding, &self.routes))?;
        // The subagent's history is compacted for its own model.
        let compactor = self
            .compaction
            .for_model(ModelBudget {
                max_history_bytes: binding.max_history_bytes,
                context_tokens: binding.context_tokens,
                reserve_output_tokens: binding.reserve_output_tokens,
            })
            .unless_server_compacts(binding.anthropic.compacts_on_server())
            .build();
        Ok(Some(SubagentModel {
            adapter,
            name: binding.label(),
            compactor: Some(Arc::from(compactor)),
            vision: binding.vision,
        }))
    }
}

/// Append an agent turn's `turn_finished` audit record and return where it
/// landed. The turn's effects have already happened, so a failure here does
/// not change its outcome: the summary simply carries no audit reference,
/// which a supervisor reads as "not verifiable".
fn record_turn_finished(
    audit: &SessionAuditHandle,
    turn_id: &str,
    terminal: &SessionEventKind,
    usage: &TurnUsage,
) -> Option<AuditReceipt> {
    let (outcome, reason) = match terminal {
        SessionEventKind::TurnCompleted => ("completed", None),
        SessionEventKind::TurnCancelled => ("cancelled", None),
        SessionEventKind::TurnFailed { reason, .. } => ("failed", *reason),
        _ => ("failed", None),
    };
    let reason = reason.map(|reason| match reason {
        TurnFailureReason::BudgetExhausted => "budget_exhausted".to_owned(),
        TurnFailureReason::AuditUnavailable => "audit_unavailable".to_owned(),
    });
    let usage = serde_json::to_value(usage).ok().map(Box::new);
    match audit.append_with_receipt(AuditEvent::TurnFinished {
        turn_id: turn_id.to_owned(),
        outcome: outcome.to_owned(),
        reason,
        usage,
    }) {
        Ok(receipt) => receipt,
        Err(error) => {
            eprintln!("xshelld audit warning: cannot record the end of turn {turn_id}: {error:#}");
            None
        }
    }
}

/// What the submitting client gets back for a turn the daemon accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmittedTurn {
    pub turn_id: String,
    /// The key that approving this turn's calls takes. The daemon keeps
    /// only its hash.
    pub approval_key: String,
}

fn approval_key_hash(key: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(key.as_bytes()).into()
}

/// Compare two hashes without stopping at the first difference.
fn hashes_match(presented: &[u8; 32], expected: &[u8; 32]) -> bool {
    presented
        .iter()
        .zip(expected)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

/// Check a client's account of who answered an approval prompt before the
/// audit trail records it.
///
/// - `cancelled` is the daemon's own record of a prompt ended by
///   cancellation; a client cannot claim it.
/// - `no_approver` means nobody could answer and the client denied the
///   call, so it cannot come with an approval.
/// - The detail code is re-validated: deserialization does not apply
///   `with_detail`'s check.
fn validated_source(
    decision: ApprovalDecision,
    source: Option<ApprovalSource>,
) -> Result<ApprovalSource> {
    let Some(source) = source else {
        return Ok(ApprovalSource::new(Approver::Unreported));
    };
    match (source.approver, decision) {
        (Approver::Cancelled, _) => {
            bail!("a client cannot report a prompt as cancelled; cancel the turn instead")
        }
        (Approver::NoApprover, ApprovalDecision::Approve) => {
            bail!("an approval cannot come from no approver")
        }
        _ => {}
    }
    let detail = source.detail.unwrap_or_default();
    Ok(ApprovalSource::new(source.approver).with_detail(detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(approver: Approver, detail: Option<&str>) -> Option<ApprovalSource> {
        Some(ApprovalSource {
            approver,
            detail: detail.map(str::to_owned),
        })
    }

    #[test]
    fn a_subagents_records_name_it_since_subagents_can_run_at_once() {
        let response = ExecutionEvent::AgentResponse {
            content: "found it".into(),
            tool_call_count: 0,
            partial: false,
            reasoning: None,
            finish_reason: None,
            usage: None,
        };
        let wrapped = ExecutionEvent::Subagent {
            agent: "delegate-2".into(),
            event: Box::new(response.clone()),
        };
        let agent_of =
            |event: &ExecutionEvent| audit_record(event).unwrap().agent().map(str::to_owned);
        assert_eq!(agent_of(&wrapped), Some("delegate-2".to_owned()));
        assert_eq!(agent_of(&response), None);
        // Tool records name it by their scoped call id, as before.
        let result = ExecutionEvent::Subagent {
            agent: "delegate-2".into(),
            event: Box::new(ExecutionEvent::ToolResult {
                call_id: "delegate-2/c1".into(),
                name: "list_directory".into(),
                result: "a".into(),
                outcome: None,
                images: Vec::new(),
            }),
        };
        assert!(matches!(
            audit_record(&result),
            Some(AuditEvent::ToolResult { call_id, .. }) if call_id == "delegate-2/c1"
        ));
    }

    #[test]
    fn turn_slots_stop_at_the_limit_and_are_given_back_when_dropped() {
        let running = Arc::new(AtomicUsize::new(0));
        let first = TurnSlot::acquire(&running, 2).unwrap();
        let second = TurnSlot::acquire(&running, 2).unwrap();
        assert!(TurnSlot::acquire(&running, 2).is_none());
        drop(first);
        let third = TurnSlot::acquire(&running, 2).unwrap();
        drop(second);
        drop(third);
        assert_eq!(running.load(Ordering::Acquire), 0);
    }

    #[test]
    fn clients_cannot_claim_a_cancelled_prompt() {
        for decision in [
            ApprovalDecision::Approve,
            ApprovalDecision::Deny,
            ApprovalDecision::AbortTurn,
        ] {
            assert!(validated_source(decision, source(Approver::Cancelled, None)).is_err());
        }
    }

    #[test]
    fn no_approver_only_denies() {
        assert!(
            validated_source(
                ApprovalDecision::Approve,
                source(Approver::NoApprover, Some("no_approval_channel"))
            )
            .is_err()
        );
        for decision in [ApprovalDecision::Deny, ApprovalDecision::AbortTurn] {
            let accepted = validated_source(
                decision,
                source(Approver::NoApprover, Some("no_approval_channel")),
            )
            .unwrap();
            assert_eq!(accepted.approver, Approver::NoApprover);
            assert_eq!(accepted.detail.as_deref(), Some("no_approval_channel"));
        }
    }

    #[test]
    fn reported_sources_are_kept_and_details_revalidated() {
        assert_eq!(
            validated_source(ApprovalDecision::Approve, None)
                .unwrap()
                .approver,
            Approver::Unreported
        );
        let accepted = validated_source(
            ApprovalDecision::Approve,
            source(Approver::ApprovalChannel, Some("Not A Code!")),
        )
        .unwrap();
        assert_eq!(accepted.approver, Approver::ApprovalChannel);
        assert_eq!(accepted.detail, None);
    }
}
