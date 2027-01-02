//! Agent turns: the local `TurnObserver`, daemon event following, approval prompts, and tool-result display.

use crate::approval_keys::{APPROVAL_SETTLE, ApprovalKeys, KeyOutcome};
use crate::audit::AuditRuntime;
use crate::completion::XshellHelper;
use crate::config::ActiveModel;
use crate::model::*;
use crate::session::SessionRuntime;
use crate::sessions_ui::*;
use crate::tools;
use anyhow::{Context, Result, bail};
use rustyline::Editor;
use rustyline::history::DefaultHistory;
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use xshell_adapters::AgentAdapter;
use xshell_audit::AuditEvent;
use xshell_core::{ChatMessage, ToolCall};
use xshell_execution::{
    ApprovalAnswer, ApprovalDecision, ApprovalSource, Approver, CancellationFlag, ExecutionEvent,
    GateReason, SharedApprover, Tool, TurnObserver, TurnPolicy, tool_summary,
};
use xshell_session::{SessionEventKind, SessionSnapshot};
use xshell_view::{AgentRenderer, RenderOptions, escape_for_prompt, sanitize_terminal_text};

pub(crate) enum DaemonTurnOutcome {
    Completed(Box<SessionSnapshot>),
    Focus(xshell_pty::ControllerAction),
}

pub(crate) fn follow_daemon_turn(
    sessions: &mut SessionRuntime,
    audit: &mut AuditRuntime,
    render_options: RenderOptions,
    escape_prefix: u8,
) -> Result<DaemonTurnOutcome> {
    // The input line stays live through the turn (docs/steering.md); what is
    // typed there is the session's draft.
    let draft_key = crate::drafts_key(sessions);
    let mut live = (crate::chat::active() && xshell_pty::controller_is_terminal())
        .then(|| crate::live::begin(&draft_key));
    let outcome =
        follow_daemon_turn_events(sessions, audit, render_options, escape_prefix, &mut live);
    if let Some(turn) = live {
        let completed = matches!(outcome, Ok(DaemonTurnOutcome::Completed(_)));
        crate::live::end(turn, completed, &draft_key);
    }
    outcome
}

/// What was typed on the input line during a daemon turn: Enter steers the
/// turn or queues the message, Ctrl-C cancels the turn.
fn handle_live_input(
    turn: &mut crate::live::LiveTurn,
    bytes: &[u8],
    sessions: &mut SessionRuntime,
) {
    let acts = if bytes.is_empty() {
        let standing = turn.standing();
        let acts = turn.idle();
        // Nothing changed: no redraw.
        if acts.is_empty() && standing == turn.standing() {
            return;
        }
        acts
    } else {
        turn.feed(bytes)
    };
    for act in acts {
        match act {
            crate::live::Act::Interrupt(how) => {
                crate::chat::turn_notice(&format!("stopping the turn and its subagents ({how})"));
                if let Err(error) = sessions.stop_current_activity() {
                    crate::chat::turn_notice(&crate::util::shown(&error));
                }
            }
            crate::live::Act::Send(text) => {
                crate::live::dispatch(turn, text, |message| sessions.steer(message.to_owned()));
            }
        }
    }
    crate::chat::live_show(turn.view());
}

fn follow_daemon_turn_events(
    sessions: &mut SessionRuntime,
    audit: &mut AuditRuntime,
    render_options: RenderOptions,
    escape_prefix: u8,
    live: &mut Option<crate::live::LiveTurn>,
) -> Result<DaemonTurnOutcome> {
    let mut renderer = AgentRenderer::new(render_options);
    let mut stdout = crate::chat::Out::new();
    let mut shell_finished: Option<(String, String)> = None;
    let mut controller = xshell_pty::ControllerInput::acquire(escape_prefix)?;
    loop {
        let (typed, action) = poll_controller(&mut controller)?;
        // Nothing typed: the line still learns of a lone Esc, and of an
        // Esc whose window has passed.
        if typed.is_empty()
            && let Some(turn) = live.as_mut()
        {
            handle_live_input(turn, &typed, sessions);
        }
        if !typed.is_empty() {
            match live.as_mut() {
                Some(turn) => handle_live_input(turn, &typed, sessions),
                None => {
                    // Structured agent output has no byte stream to receive
                    // ordinary keystrokes. Ring the terminal bell instead of
                    // silently treating them as agent or shell input.
                    print!("\x07");
                    io::stdout().flush()?;
                }
            }
        }
        if let Some(action) = action {
            match action {
                xshell_pty::ControllerAction::Help => {
                    print_controller_help()?;
                }
                xshell_pty::ControllerAction::Terminate => {
                    sessions.stop_current_activity()?;
                }
                action => {
                    renderer.finish(&mut stdout)?;
                    return Ok(DaemonTurnOutcome::Focus(action));
                }
            }
        }
        let batch = sessions.events(if controller.is_some() { 50 } else { 1_000 })?;
        if let Some(sequence) = batch.truncated_before {
            eprintln!("xshell: session event replay was truncated before sequence {sequence}");
        }
        if batch.events.is_empty() && batch.active_turn_id.is_none() {
            bail!("session turn ended without a terminal event");
        }
        for record in batch.events {
            let sequence = record.sequence;
            match record.event {
                SessionEventKind::TurnStarted {
                    approval,
                    requested_approval,
                    limits,
                    requested_limits,
                    ..
                } => {
                    if let Some(requested) = requested_approval {
                        eprintln!(
                            "xshell: session host limits approval to \"{approval}\"; \
requested \"{requested}\" was not applied"
                        );
                    }
                    if let (Some(applied), Some(_)) = (limits, requested_limits) {
                        eprintln!(
                            "xshell: session host lowered this turn's limits to its ceiling: {}",
                            applied.summary()
                        );
                    }
                }
                SessionEventKind::Execution { event } => {
                    // A subagent's events are shown tagged with its name. Its
                    // text is not streamed: its final answer reaches the
                    // terminal as the delegate_task tool result.
                    let (agent, event) = event.into_innermost();
                    if let Some(agent) = &agent {
                        crate::chat::subagent_event(agent, &event);
                    }
                    let tag = agent_tag(agent.as_deref());
                    match event {
                        ExecutionEvent::TextDelta { text } => {
                            if agent.is_none() {
                                crate::chat::record_text(text.len());
                                renderer.push(&text, &mut stdout)?;
                            }
                        }
                        ExecutionEvent::AgentResponse {
                            content,
                            tool_call_count,
                            partial,
                            reasoning,
                            finish_reason,
                            usage,
                        } => {
                            if agent.is_none()
                                && let Some(usage) = &usage
                            {
                                crate::chat::record_usage(usage);
                            }
                            if agent.is_none() {
                                if !renderer.received_delta() && !content.is_empty() {
                                    renderer.push(&content, &mut stdout)?;
                                }
                                renderer.finish(&mut stdout)?;
                                renderer = AgentRenderer::new(render_options);
                            }
                            warn_if_truncated(finish_reason.as_deref());
                            audit.append_execution(AuditEvent::AgentResponse {
                                content,
                                tool_call_count,
                                partial,
                                reasoning,
                                finish_reason,
                                usage: usage.map(Into::into),
                                agent: agent.clone(),
                            })?;
                        }
                        ExecutionEvent::AutoContinued { reason, prompt } => {
                            print_auto_continue(&reason);
                            audit.append_execution(AuditEvent::AutoContinued {
                                reason,
                                prompt,
                                agent: agent.clone(),
                            })?;
                        }
                        ExecutionEvent::WaitingForJobs { jobs } => {
                            eprintln!("{}", format_waiting_for_jobs(&jobs));
                        }
                        ExecutionEvent::ToolRequested { call } => {
                            println!(
                                "{}",
                                crate::chat::tool_request(
                                    &tag,
                                    &escape_for_prompt(&tool_summary(&call))
                                )
                            );
                            audit.append_execution(AuditEvent::ToolRequested {
                                call_id: call.id,
                                name: call.name,
                                arguments: call.arguments,
                            })?;
                        }
                        ExecutionEvent::ApprovalRequested {
                            call,
                            reason,
                            target,
                        } => {
                            if let Some(turn) = live.as_mut() {
                                crate::live::clear_the_way(turn);
                            }
                            print_approval_preview(&call, target.as_deref());
                            // Asked again if the daemon refuses the answer:
                            // a turn another client started can be denied or
                            // ended from here, not approved (F27).
                            loop {
                                print!("{tag}");
                                match confirm_daemon_tool(
                                    &call,
                                    reason.unwrap_or(GateReason::ShellExecution),
                                    &mut controller,
                                )? {
                                    ApprovalPromptOutcome::Decision(decision) => {
                                        match sessions.approve(
                                            record.turn_id.clone(),
                                            call.id.clone(),
                                            decision,
                                        ) {
                                            Ok(()) => break,
                                            Err(error)
                                                if error
                                                    .is::<xshell_session::ApprovalUnauthorized>(
                                                    ) =>
                                            {
                                                eprintln!(
                                                    "xshell: this turn was started by another \
client, so it cannot be approved from here. Answer n to deny the call or q to end the turn."
                                                );
                                            }
                                            Err(error) => return Err(error),
                                        }
                                    }
                                    ApprovalPromptOutcome::Focus(action) => {
                                        renderer.finish(&mut stdout)?;
                                        return Ok(DaemonTurnOutcome::Focus(action));
                                    }
                                }
                            }
                        }
                        ExecutionEvent::ToolDecision {
                            call_id,
                            decision,
                            basis,
                            approval,
                        } => {
                            audit.append_execution(xshell_session::audit_tool_decision(
                                &call_id,
                                approval_decision_name(decision),
                                basis.as_ref(),
                                approval.as_ref(),
                            ))?;
                        }
                        ExecutionEvent::ToolSkipped { call_id, .. } => {
                            audit.append_execution(xshell_session::audit_tool_decision(
                                &call_id,
                                "skipped_after_abort",
                                None,
                                None,
                            ))?;
                        }
                        ExecutionEvent::ToolResult {
                            call_id,
                            name,
                            result,
                            outcome,
                            images,
                        } => {
                            audit.append_execution(AuditEvent::ToolResult {
                                call_id,
                                name,
                                result: result.clone(),
                                outcome: outcome.map(|outcome| outcome.as_str().to_owned()),
                                images: images.iter().map(xshell_session::audit_image).collect(),
                            })?;
                            print!("{tag}");
                            print_tool_result(&result);
                        }
                        ExecutionEvent::TurnAborted => {
                            println!("{tag}agent turn aborted; no remaining tools were executed");
                        }
                        ExecutionEvent::HistoryCompacted { report } => {
                            print_compaction(&report);
                            audit.append_execution(
                                xshell_session::audit_compaction(&report).with_agent(agent.clone()),
                            )?;
                        }
                        ExecutionEvent::ProviderRetry {
                            attempt,
                            limit,
                            delay_ms,
                            reason,
                        } => {
                            println!(
                                "{tag}{}",
                                format_provider_retry(attempt, limit, delay_ms, &reason)
                            );
                        }
                        ExecutionEvent::CredentialRefreshed { profile, reason } => {
                            audit.append_execution(AuditEvent::CredentialRefreshed {
                                profile,
                                reason,
                                agent: agent.clone(),
                            })?;
                        }
                        ExecutionEvent::SubagentStarted {
                            agent,
                            task,
                            tools,
                            model,
                        } => {
                            print_subagent_started(&agent, &task, &tools, model.as_deref());
                            crate::chat::subagent_started(&agent, model.as_deref());
                            audit.append_execution(AuditEvent::SubagentStarted {
                                agent,
                                task,
                                tools,
                                model,
                            })?;
                        }
                        ExecutionEvent::SubagentFinished {
                            agent,
                            outcome,
                            message,
                        } => {
                            print_subagent_finished(&agent, &outcome, message.as_deref());
                            crate::chat::subagent_finished(&agent);
                            audit.append_execution(AuditEvent::SubagentFinished {
                                agent,
                                outcome,
                                message,
                            })?;
                        }
                        // Removed by `into_innermost` above.
                        ExecutionEvent::Subagent { .. } => {}
                        ExecutionEvent::Steered { message } => {
                            renderer.finish(&mut stdout)?;
                            renderer = AgentRenderer::new(render_options);
                            crate::chat::echo_steered(&message);
                            crate::chat::record_text(message.len());
                            if let Some(turn) = live.as_mut() {
                                turn.steered(&message);
                                crate::chat::live_show(turn.view());
                            }
                            audit.append_execution(AuditEvent::Input {
                                route: "steer".into(),
                                text: message,
                                images: Vec::new(),
                            })?;
                        }
                    }
                }
                SessionEventKind::ShellOutput { stream, text } => {
                    if stream == "stderr" {
                        eprint!("{text}");
                        io::stderr().flush()?;
                    } else {
                        write!(stdout, "{text}")?;
                        stdout.flush()?;
                    }
                }
                SessionEventKind::WorkingDirectoryChanged { cwd } => {
                    audit.append_execution(AuditEvent::WorkingDirectoryChanged {
                        cwd: cwd.display().to_string(),
                    })?;
                }
                SessionEventKind::ShellFinished { command, status } => {
                    if status != "exit status: 0" && status != "working directory changed" {
                        eprintln!(
                            "xshell: command finished with {}",
                            escape_for_prompt(&status)
                        );
                    }
                    shell_finished = Some((command, status));
                }
                SessionEventKind::TurnCompleted => {
                    sessions.mark_turn_finished();
                    renderer.finish(&mut stdout)?;
                    sessions.acknowledge_event(sequence)?;
                    let snapshot = sessions.refresh_snapshot()?;
                    if let Some((command, status)) = shell_finished.take() {
                        audit.append_execution(AuditEvent::ShellFinished {
                            command,
                            outcome: status,
                            cwd: snapshot.descriptor.cwd.display().to_string(),
                        })?;
                    }
                    return Ok(DaemonTurnOutcome::Completed(Box::new(snapshot)));
                }
                SessionEventKind::TurnFailed { message, .. } => {
                    sessions.mark_turn_finished();
                    renderer.finish(&mut stdout)?;
                    sessions.acknowledge_event(sequence)?;
                    bail!("{message}");
                }
                SessionEventKind::TurnCancelled => {
                    sessions.mark_turn_finished();
                    renderer.finish(&mut stdout)?;
                    sessions.acknowledge_event(sequence)?;
                    bail!("session turn was cancelled");
                }
                // Usage and audit identifiers are for headless supervisors.
                SessionEventKind::TurnSummary { .. } => {}
            }
            sessions.acknowledge_event(sequence)?;
        }
    }
}

/// Keys typed since the last poll, and a controller action among them.
fn poll_controller(
    controller: &mut Option<xshell_pty::ControllerInput>,
) -> Result<(Vec<u8>, Option<xshell_pty::ControllerAction>)> {
    let Some(controller) = controller else {
        return Ok((Vec::new(), None));
    };
    controller.read(Duration::ZERO)
}

pub(crate) fn print_controller_help() -> Result<()> {
    print!(
        "\r\n[xshell: d detach | s switch | l last | n/p next/previous | q stop activity | ? help]\r\n"
    );
    io::stdout().flush()?;
    Ok(())
}

enum ApprovalPromptOutcome {
    Decision(ApprovalDecision),
    Focus(xshell_pty::ControllerAction),
}

fn confirm_daemon_tool(
    call: &ToolCall,
    reason: GateReason,
    controller: &mut Option<xshell_pty::ControllerInput>,
) -> Result<ApprovalPromptOutcome> {
    let Some(controller) = controller else {
        return confirm_tool(call, reason).map(ApprovalPromptOutcome::Decision);
    };
    let why = match reason {
        GateReason::ShellExecution | GateReason::FileWrite => String::new(),
        GateReason::SensitivePath => " (matches sensitive-path policy)".to_owned(),
        GateReason::Policy => " (the approval policy requires approval)".to_owned(),
        GateReason::ToolDeclared => " (the tool requires approval)".to_owned(),
    };
    let prompt = crate::chat::approval_prompt(
        &escape_for_prompt(&tools::summary(call)),
        &why,
        "[y+Enter/N/q]",
    );
    // F20: keys typed while the agent worked, or in flight when the prompt
    // appeared, must not answer it. See `approval_keys` for the rules.
    let mut keys = ApprovalKeys::default();
    loop {
        controller.discard_pending()?;
        print!("{}{prompt}", prompt_reset());
        io::stdout().flush()?;
        let settled = std::time::Instant::now() + APPROVAL_SETTLE;
        let mut discarded = false;
        while let Some(wait) = settled.checked_duration_since(std::time::Instant::now()) {
            let (bytes, action) = controller.read(wait)?;
            discarded |= !bytes.is_empty() || action.is_some();
        }
        controller.discard_pending()?;
        if discarded {
            print!("\x07");
            io::stdout().flush()?;
        }
        keys.clear();
        let outcome = loop {
            let (bytes, action) = controller.read(Duration::from_millis(100))?;
            if let Some(action) = action {
                match action {
                    xshell_pty::ControllerAction::Help => print_controller_help()?,
                    xshell_pty::ControllerAction::Terminate => {
                        println!("q");
                        return Ok(ApprovalPromptOutcome::Decision(ApprovalDecision::AbortTurn));
                    }
                    action => {
                        println!();
                        return Ok(ApprovalPromptOutcome::Focus(action));
                    }
                }
            }
            if bytes.is_empty() {
                continue;
            }
            let shown = keys.typed().len();
            let outcome = keys.feed(&bytes);
            if outcome == KeyOutcome::Pending {
                // Echo the partial `yes`, honouring backspace.
                let typed = keys.typed();
                for _ in typed.len()..shown {
                    print!("\x08 \x08");
                }
                if typed.len() > shown {
                    print!("{}", String::from_utf8_lossy(&typed[shown..]));
                }
                io::stdout().flush()?;
                continue;
            }
            break outcome;
        };
        match outcome {
            KeyOutcome::Decided(decision) => {
                println!(
                    "\r\n{}",
                    match decision {
                        ApprovalDecision::Approve => "approved",
                        ApprovalDecision::Deny => "denied",
                        ApprovalDecision::AbortTurn => "turn aborted",
                    }
                );
                crate::chat::after_approval();
                return Ok(ApprovalPromptOutcome::Decision(decision));
            }
            KeyOutcome::Reprompt | KeyOutcome::Pending => {
                println!(
                    "\r\nNot an answer; pending input discarded. Type y then Enter to approve, \
                     n or Enter to deny, q to abort the turn."
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_runtime_snapshot(
    snapshot: SessionSnapshot,
    active_model: &mut ActiveModel,
    agent: &mut Box<dyn AgentAdapter>,
    cwd: &mut PathBuf,
    history: &mut Vec<ChatMessage>,
    default_system_prompt: &str,
    editor: &mut Editor<XshellHelper, DefaultHistory>,
    daemon_owned: bool,
) -> Result<()> {
    restore_session_state(snapshot, active_model, cwd, history, default_system_prompt)?;
    *agent = build_adapter(active_model, !daemon_owned)?;
    if let Some(helper) = editor.helper_mut() {
        helper.set_cwd(cwd.clone());
    }
    Ok(())
}

/// Observer for turns executed in-process (no session daemon). It renders
/// streamed output, prompts for approvals, and appends audit events exactly
/// as `follow_daemon_turn` does for daemon-executed turns, so both paths
/// share `xshell_execution::run_agent_turn` and cannot drift apart.
pub(crate) struct LocalObserver<'a> {
    pub(crate) audit: &'a mut AuditRuntime,
    pub(crate) render_options: RenderOptions,
    pub(crate) renderer: AgentRenderer,
    pub(crate) cwd: &'a Path,
    pub(crate) cancellation: CancellationFlag,
    /// Calls approved without a prompt, by scoped id, so the read-only
    /// policy note is printed only for tools that ran on the policy's say.
    /// Kept per call: subagents that run at the same time interleave.
    pub(crate) approved_unprompted: HashSet<String>,
    /// First error raised while rendering or auditing. The engine's observer
    /// interface is infallible, so failures are captured here and surfaced
    /// after the turn returns.
    pub(crate) failure: Option<anyhow::Error>,
    /// The input line read while the turn runs (docs/steering.md).
    pub(crate) live: Option<std::sync::Arc<crate::live::LocalShared>>,
    /// Puts the prompts, for the root agent and for subagents that run at
    /// the same time.
    pub(crate) approver: Arc<TerminalApprover>,
}

/// Puts approval prompts to the person at this terminal, one at a time.
pub(crate) struct TerminalApprover {
    /// The subagent whose approval is about to be asked for, so the prompt
    /// can name it.
    agent: Mutex<Option<String>>,
    cancellation: CancellationFlag,
    /// The first error reading an answer; the turn is cancelled with it.
    failure: Mutex<Option<anyhow::Error>>,
    /// The input line read while the turn runs: a prompt reads a line, so
    /// the input thread lets go of the terminal while it is asked.
    live: Mutex<Option<std::sync::Arc<crate::live::LocalShared>>>,
}

impl TerminalApprover {
    pub(crate) fn set_live(&self, live: Option<std::sync::Arc<crate::live::LocalShared>>) {
        *self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = live;
    }
}

#[async_trait::async_trait]
impl SharedApprover for TerminalApprover {
    async fn approve(&self, call: &ToolCall, reason: GateReason) -> ApprovalAnswer {
        let agent = self
            .agent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(agent) = agent {
            print!("{}", agent_tag(Some(&agent)));
        }
        let live = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(live) = &live {
            live.pause();
        }
        let answered = confirm_tool(call, reason);
        if let Some(live) = &live {
            live.resume();
        }
        let decision = match answered {
            Ok(decision) => decision,
            Err(error) => {
                let mut failure = self
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                failure.get_or_insert(error);
                self.cancellation.cancel();
                ApprovalDecision::AbortTurn
            }
        };
        ApprovalAnswer::new(decision, ApprovalSource::new(Approver::Interactive))
    }
}

impl<'a> LocalObserver<'a> {
    fn new(audit: &'a mut AuditRuntime, render_options: RenderOptions, cwd: &'a Path) -> Self {
        let cancellation = CancellationFlag::default();
        Self {
            audit,
            render_options,
            renderer: AgentRenderer::new(render_options),
            cwd,
            cancellation: cancellation.clone(),
            approved_unprompted: HashSet::new(),
            failure: None,
            live: None,
            approver: Arc::new(TerminalApprover {
                agent: Mutex::new(None),
                cancellation,
                failure: Mutex::new(None),
                live: Mutex::new(None),
            }),
        }
    }

    fn record(&mut self, result: Result<()>) {
        if let Err(error) = result
            && self.failure.is_none()
        {
            self.failure = Some(error);
            self.cancellation.cancel();
        }
    }

    fn finish(mut self, outcome: Result<()>) -> Result<()> {
        let flush = self
            .renderer
            .finish(&mut io::stdout())
            .context("could not render agent response");
        self.record(flush);
        let prompt_failure = self
            .approver
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match (outcome, self.failure.or(prompt_failure)) {
            (_, Some(error)) => Err(error),
            (Err(error), None) => Err(error),
            (Ok(()), None) => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl TurnObserver for LocalObserver<'_> {
    fn emit(&mut self, event: ExecutionEvent) {
        let mut stdout = crate::chat::Out::new();
        // Shown as in `follow_daemon_turn`: tagged, with subagent text left
        // to arrive as the delegate_task tool result.
        let (agent, event) = event.into_innermost();
        if let Some(agent) = &agent {
            crate::chat::subagent_event(agent, &event);
        }
        let tag = agent_tag(agent.as_deref());
        let result: Result<()> = match event {
            ExecutionEvent::TextDelta { .. } if agent.is_some() => Ok(()),
            ExecutionEvent::TextDelta { text } => {
                crate::chat::record_text(text.len());
                self.renderer
                    .push(&text, &mut stdout)
                    .context("could not render agent response")
            }
            ExecutionEvent::AgentResponse {
                content,
                tool_call_count,
                partial,
                reasoning,
                finish_reason,
                usage,
            } => {
                if agent.is_none()
                    && let Some(usage) = &usage
                {
                    crate::chat::record_usage(usage);
                }
                let mut result = Ok(());
                if agent.is_none() {
                    if !self.renderer.received_delta() && !content.is_empty() {
                        result = self
                            .renderer
                            .push(&content, &mut stdout)
                            .context("could not render agent response");
                    }
                    result = result.and(
                        self.renderer
                            .finish(&mut stdout)
                            .context("could not render agent response"),
                    );
                    self.renderer = AgentRenderer::new(self.render_options);
                    if !partial && tool_call_count == 0 {
                        println!();
                    }
                }
                warn_if_truncated(finish_reason.as_deref());
                result.and(self.audit.append(AuditEvent::AgentResponse {
                    content,
                    tool_call_count,
                    partial,
                    reasoning,
                    finish_reason,
                    usage: usage.map(Into::into),
                    agent: agent.clone(),
                }))
            }
            ExecutionEvent::AutoContinued { reason, prompt } => {
                print_auto_continue(&reason);
                self.audit.append(AuditEvent::AutoContinued {
                    reason,
                    prompt,
                    agent: agent.clone(),
                })
            }
            ExecutionEvent::WaitingForJobs { jobs } => {
                eprintln!("{}", format_waiting_for_jobs(&jobs));
                Ok(())
            }
            ExecutionEvent::ToolRequested { call } => {
                println!(
                    "\n{}",
                    crate::chat::tool_request(&tag, &escape_for_prompt(&tool_summary(&call)))
                );
                self.audit.append(AuditEvent::ToolRequested {
                    call_id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                })
            }
            // The prompt itself is issued from `approve`; nothing to echo.
            ExecutionEvent::ApprovalRequested { call, target, .. } => {
                *self
                    .approver
                    .agent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = agent;
                print_approval_preview(&call, target.as_deref());
                Ok(())
            }
            ExecutionEvent::ToolDecision {
                call_id,
                decision,
                basis,
                approval,
            } => {
                if decision == ApprovalDecision::Approve && approval.is_none() {
                    self.approved_unprompted.insert(call_id.clone());
                }
                self.audit.append(xshell_session::audit_tool_decision(
                    &call_id,
                    approval_decision_name(decision),
                    basis.as_ref(),
                    approval.as_ref(),
                ))
            }
            ExecutionEvent::ToolSkipped { call_id, .. } => self.audit.append(
                xshell_session::audit_tool_decision(&call_id, "skipped_after_abort", None, None),
            ),
            ExecutionEvent::ToolResult {
                call_id,
                name,
                result,
                outcome,
                images,
            } => {
                // Only for tools that are read-only: not run_shell, and not
                // delegate_task, whose subagent made its own decisions.
                if self.approved_unprompted.remove(&call_id)
                    && Tool::from_name(&name).is_some_and(Tool::is_read_only)
                {
                    println!(
                        "policy: allowed read-only tool within {}",
                        self.cwd.display()
                    );
                }
                let appended = self.audit.append(AuditEvent::ToolResult {
                    call_id,
                    name,
                    result: result.clone(),
                    outcome: outcome.map(|outcome| outcome.as_str().to_owned()),
                    images: images.iter().map(xshell_session::audit_image).collect(),
                });
                print!("{tag}");
                print_tool_result(&result);
                appended
            }
            ExecutionEvent::TurnAborted => {
                println!("{tag}agent turn aborted; no remaining tools were executed\n");
                Ok(())
            }
            ExecutionEvent::HistoryCompacted { report } => {
                print_compaction(&report);
                self.audit
                    .append(xshell_session::audit_compaction(&report).with_agent(agent.clone()))
            }
            ExecutionEvent::ProviderRetry {
                attempt,
                limit,
                delay_ms,
                reason,
            } => {
                println!(
                    "{tag}{}",
                    format_provider_retry(attempt, limit, delay_ms, &reason)
                );
                Ok(())
            }
            ExecutionEvent::CredentialRefreshed { profile, reason } => {
                self.audit.append(AuditEvent::CredentialRefreshed {
                    profile,
                    reason,
                    agent: agent.clone(),
                })
            }
            ExecutionEvent::SubagentStarted {
                agent,
                task,
                tools,
                model,
            } => {
                print_subagent_started(&agent, &task, &tools, model.as_deref());
                crate::chat::subagent_started(&agent, model.as_deref());
                self.audit.append(AuditEvent::SubagentStarted {
                    agent,
                    task,
                    tools,
                    model,
                })
            }
            ExecutionEvent::SubagentFinished {
                agent,
                outcome,
                message,
            } => {
                print_subagent_finished(&agent, &outcome, message.as_deref());
                crate::chat::subagent_finished(&agent);
                self.audit.append(AuditEvent::SubagentFinished {
                    agent,
                    outcome,
                    message,
                })
            }
            // Removed by `into_innermost` above.
            ExecutionEvent::Subagent { .. } => Ok(()),
            ExecutionEvent::Steered { message } => {
                let flush = self
                    .renderer
                    .finish(&mut stdout)
                    .context("could not render agent response");
                self.renderer = AgentRenderer::new(self.render_options);
                crate::chat::echo_steered(&message);
                crate::chat::record_text(message.len());
                if let Some(live) = &self.live {
                    live.steered(&message);
                }
                flush.and(self.audit.append(AuditEvent::Input {
                    route: "steer".into(),
                    text: message,
                    images: Vec::new(),
                }))
            }
        };
        self.record(result);
    }

    fn cancellation(&self) -> CancellationFlag {
        self.cancellation.clone()
    }

    fn take_steering(&mut self) -> Vec<String> {
        self.live
            .as_ref()
            .map(|live| live.take_steering())
            .unwrap_or_default()
    }

    async fn approve(&mut self, call: &ToolCall, reason: GateReason) -> ApprovalAnswer {
        self.approver.approve(call, reason).await
    }

    fn shared_approver(&self) -> Option<Arc<dyn SharedApprover>> {
        Some(Arc::clone(&self.approver) as Arc<dyn SharedApprover>)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_agent_turn(
    agent: &mut dyn AgentAdapter,
    history: &mut Vec<ChatMessage>,
    message: String,
    cwd: &Path,
    policy: &TurnPolicy,
    audit: &mut AuditRuntime,
    render_options: RenderOptions,
    escape_prefix: u8,
) -> Result<()> {
    // This process executes, so it records the turn's authority before
    // anything runs under it, as the daemon does. The mode and limits are
    // the ones this process chose; nothing lowered them.
    audit.append(xshell_session::audit_turn_started(
        &uuid::Uuid::new_v4().to_string(),
        policy.approval,
        None,
        &policy.limits,
        None,
        &policy.rules,
        &policy.tools,
        &[],
    ))?;
    let mut observer = LocalObserver::new(audit, render_options, cwd);
    // What the person types while the turn runs steers it or waits for the
    // next turn. In raw mode Ctrl-C arrives as a key, and the input thread
    // cancels with it.
    let live = crate::live::LocalLive::start(observer.cancellation.clone(), escape_prefix);
    observer.live = live.as_ref().map(crate::live::LocalLive::shared);
    observer.approver.set_live(observer.live.clone());
    // Ctrl-C cancels this turn rather than ending xshell: the turn stops at
    // its next safe point and the prompt comes back.
    let cancellation = observer.cancellation.clone();
    let interrupt = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            crate::chat::notice("cancelling the turn (Ctrl-C)");
            cancellation.cancel();
        }
    });
    let outcome =
        xshell_execution::run_agent_turn(agent, history, message, cwd, policy, &mut observer).await;
    interrupt.abort();
    let cancelled = observer.cancellation.is_cancelled();
    let result = observer.finish(outcome);
    if let Some(live) = live {
        live.finish(result.is_ok() && !cancelled);
    }
    result
}

/// The session-wide compaction default, overridden by the active model's own
/// budget when its profile sets one.
pub(crate) fn turn_policy_for(
    base: &TurnPolicy,
    session_default: &xshell_execution::CompactionConfig,
    active: &ActiveModel,
    limits: xshell_execution::TurnLimits,
) -> TurnPolicy {
    // Subagents that run at the same time each need an adapter of their
    // own, built from the same model as this turn's.
    let model = active.clone();
    let factory: xshell_execution::ModelFactory = Arc::new(move || build_adapter(&model, true));
    base.clone()
        .with_model_factory(factory)
        .with_limits(limits)
        .with_compaction(
            &session_default
                .for_model(xshell_execution::ModelBudget {
                    max_history_bytes: active.max_history_bytes,
                    context_tokens: active.context_tokens,
                    reserve_output_tokens: active.reserve_output_tokens,
                })
                .unless_server_compacts(active.anthropic.compacts_on_server()),
        )
}

/// The model's output hit the provider's token limit; the turn ends there.
pub(crate) const TRUNCATED_RESPONSE_NOTICE: &str =
    "xshell: the model's response was cut off by the provider's output token limit";

pub(crate) fn warn_if_truncated(finish_reason: Option<&str>) {
    if finish_reason == Some("length") {
        eprintln!("{TRUNCATED_RESPONSE_NOTICE}");
    }
}

/// A prefix naming the subagent an event came from; empty for the root agent.
pub(crate) fn agent_tag(agent: Option<&str>) -> String {
    agent.map_or_else(String::new, |agent| {
        format!("[{}] ", sanitize_terminal_text(agent))
    })
}

pub(crate) fn print_subagent_started(
    agent: &str,
    task: &str,
    tools: &[String],
    model: Option<&str>,
) {
    println!("\n{}", format_subagent_started(agent, task, tools, model));
}

pub(crate) fn format_subagent_started(
    agent: &str,
    task: &str,
    tools: &[String],
    model: Option<&str>,
) -> String {
    let tools = if tools.is_empty() {
        "no tools".to_owned()
    } else {
        escape_for_prompt(&tools.join(", "))
    };
    let model = model
        .map(|model| format!(", on {}", escape_for_prompt(model)))
        .unwrap_or_default();
    // The task is model-written; escape it like a tool summary.
    format!(
        "{}subagent started ({tools}{model}): {}",
        agent_tag(Some(agent)),
        escape_for_prompt(task.lines().next().unwrap_or_default())
    )
}

pub(crate) fn print_subagent_finished(agent: &str, outcome: &str, message: Option<&str>) {
    println!("{}", format_subagent_finished(agent, outcome, message));
}

pub(crate) fn format_subagent_finished(
    agent: &str,
    outcome: &str,
    message: Option<&str>,
) -> String {
    match message {
        Some(message) => format!(
            "{}subagent {}: {}",
            agent_tag(Some(agent)),
            escape_for_prompt(outcome),
            sanitize_terminal_text(message)
        ),
        None => format!(
            "{}subagent {}",
            agent_tag(Some(agent)),
            escape_for_prompt(outcome)
        ),
    }
}

pub(crate) fn print_auto_continue(reason: &str) {
    eprintln!("{}", format_auto_continue(reason));
}

/// The notice that the turn is waiting on background jobs. The job lines
/// quote model-written commands, so they are escaped.
pub(crate) fn format_waiting_for_jobs(jobs: &str) -> String {
    let mut text = String::from(
        "xshell: the agent answered while background jobs run; waiting for the next to end \
(Ctrl-C to stop the turn)",
    );
    for line in jobs.lines() {
        text.push_str("\n  ");
        text.push_str(&escape_for_prompt(line));
    }
    text
}

pub(crate) fn format_auto_continue(reason: &str) -> String {
    format!(
        "xshell: model stopped mid-task ({}); asking it to continue",
        escape_for_prompt(reason)
    )
}

pub(crate) fn print_compaction(report: &xshell_execution::CompactionReport) {
    eprintln!("{}", format_compaction(report));
}

pub(crate) fn format_compaction(report: &xshell_execution::CompactionReport) -> String {
    if report.kind == xshell_execution::CompactionKind::Provider {
        // The provider's summary replaced the earlier conversation for the
        // model; xshell's own history still has all of it.
        let tokens = match (report.tokens_before, report.tokens_after) {
            (Some(before), Some(after)) => format!(", {before} -> {after} prompt tokens"),
            _ => String::new(),
        };
        return format!(
            "xshell: conversation compacted by the provider ({}): the model now sees a summary \
of the earlier conversation{tokens}",
            escape_for_prompt(&report.compactor)
        );
    }
    // `turns_removed == 0` with a size change means oversized tool results
    // were elided from the current turn instead of whole turns being dropped.
    let action = if report.turns_removed > 0 {
        format!("dropped {} older turn(s)", report.turns_removed)
    } else {
        "elided oversized tool results".to_owned()
    };
    format!(
        "xshell: history compacted ({}): {action}, {} -> {} messages, {} -> {} bytes",
        escape_for_prompt(&report.compactor),
        report.messages_before,
        report.messages_after,
        report.bytes_before,
        report.bytes_after
    )
}

pub(crate) fn approval_decision_name(decision: ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::Approve => "approve",
        ApprovalDecision::Deny => "deny",
        ApprovalDecision::AbortTurn => "abort_turn",
    }
}

/// Print what a file write will do above its approval prompt. Every line is
/// model output, escaped so it cannot redraw the terminal.
pub(crate) fn print_approval_preview(call: &ToolCall, target: Option<&str>) {
    for line in tools::approval_preview(call, target) {
        println!("{}", escape_for_prompt(&line));
    }
}

/// Written before an approval prompt on a terminal. Whatever was printed
/// before the prompt must not leave a text attribute in force, such as
/// "concealed", that would hide the prompt (F35).
fn prompt_reset() -> &'static str {
    if io::IsTerminal::is_terminal(&io::stdout()) {
        "\x1b[0m"
    } else {
        ""
    }
}

pub(crate) fn confirm_tool(call: &ToolCall, reason: GateReason) -> Result<ApprovalDecision> {
    loop {
        // Tool arguments are model-controlled. Escape them so the command the
        // user approves is exactly the command that will run: no control
        // sequences can redraw the line, and embedded newlines are visible.
        let why = match reason {
            GateReason::ShellExecution | GateReason::FileWrite => String::new(),
            GateReason::SensitivePath => " (matches sensitive-path policy)".to_owned(),
            GateReason::Policy => " (the approval policy requires approval)".to_owned(),
            GateReason::ToolDeclared => " (the tool requires approval)".to_owned(),
        };
        // F20: a line typed ahead of the prompt, or while it was being drawn,
        // is discarded rather than taken as the answer.
        crate::approval_keys::discard_line_typeahead()?;
        print!(
            "{}{}",
            prompt_reset(),
            crate::chat::approval_prompt(
                &escape_for_prompt(&tools::summary(call)),
                &why,
                "[y/N/q]"
            )
        );
        io::stdout()
            .flush()
            .context("could not flush approval prompt")?;
        crate::approval_keys::settle_line_prompt()?;
        let mut answer = String::new();
        let bytes_read = io::stdin()
            .read_line(&mut answer)
            .context("could not read approval")?;
        if bytes_read == 0 {
            return Ok(ApprovalDecision::AbortTurn);
        }
        if let Some(decision) = parse_approval_response(&answer) {
            crate::chat::after_approval();
            return Ok(decision);
        }
        eprintln!("Please answer y (approve), n (deny), or q (abort turn).");
    }
}

pub(crate) fn parse_approval_response(answer: &str) -> Option<ApprovalDecision> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(ApprovalDecision::Approve),
        "" | "n" | "no" => Some(ApprovalDecision::Deny),
        "q" | "quit" | "abort" => Some(ApprovalDecision::AbortTurn),
        _ => None,
    }
}

pub(crate) fn print_tool_result(result: &str) {
    print!("{}", crate::chat::tool_result(&format_tool_result(result)));
}

pub(crate) fn format_tool_result(result: &str) -> String {
    const DISPLAY_LIMIT: usize = 4 * 1024;
    let end = floor_char_boundary(result, result.len().min(DISPLAY_LIMIT));
    // Tool output (file contents, command stdout) is untrusted terminal text.
    let mut text = format!("tool result:\n{}\n", sanitize_terminal_text(&result[..end]));
    if end < result.len() {
        text.push_str("[terminal display truncated; full result returned to agent]\n");
    }
    text
}

pub(crate) fn floor_char_boundary(value: &str, mut index: usize) -> usize {
    while !value.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// The line shown when a failed provider request is about to be sent again.
pub(crate) fn format_provider_retry(
    attempt: usize,
    limit: usize,
    delay_ms: u64,
    reason: &str,
) -> String {
    let seconds = delay_ms.div_ceil(1000);
    // The reason can quote the provider's error body.
    format!(
        "\nxshell: the model request failed ({}); retrying in {seconds}s \
(retry {attempt} of {limit})",
        sanitize_terminal_text(reason)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f22_turn_notices_built_from_remote_text_hold_no_control_sequence() {
        let hostile = "x\x1b]52;c;Zm9v\x07\x1b[2Jy";
        let notices = [
            format_provider_retry(1, 3, 1000, hostile),
            format_auto_continue(hostile),
            format_subagent_finished("worker", hostile, None),
            format_subagent_finished("worker", hostile, Some(hostile)),
            format_subagent_started("worker", "task", &[hostile.to_owned()], None),
        ];
        for notice in notices {
            assert!(!notice.contains(['\x1b', '\x07']), "{notice:?}");
        }
    }

    #[test]
    fn a_provider_compaction_is_described_as_a_summary_not_as_dropped_turns() {
        let history = [xshell_core::ChatMessage::user("hello")];
        let mut report = xshell_execution::CompactionReport::by_provider(
            "anthropic",
            &history,
            xshell_core::ProviderCompaction {
                tokens_before: Some(180_000),
                tokens_after: Some(3030),
            },
        );
        assert_eq!(
            format_compaction(&report),
            "xshell: conversation compacted by the provider (anthropic): the model now sees a \
summary of the earlier conversation, 180000 -> 3030 prompt tokens"
        );
        report.tokens_before = None;
        assert_eq!(
            format_compaction(&report),
            "xshell: conversation compacted by the provider (anthropic): the model now sees a \
summary of the earlier conversation"
        );
        report.kind = xshell_execution::CompactionKind::Client;
        assert!(format_compaction(&report).starts_with("xshell: history compacted (anthropic)"));
    }

    #[test]
    fn approval_prompt_distinguishes_deny_from_abort() {
        assert_eq!(
            parse_approval_response("y"),
            Some(ApprovalDecision::Approve)
        );
        assert_eq!(parse_approval_response(""), Some(ApprovalDecision::Deny));
        assert_eq!(parse_approval_response("no"), Some(ApprovalDecision::Deny));
        assert_eq!(
            parse_approval_response("q"),
            Some(ApprovalDecision::AbortTurn)
        );
        assert_eq!(
            parse_approval_response("abort"),
            Some(ApprovalDecision::AbortTurn)
        );
        assert_eq!(parse_approval_response("maybe"), None);
    }
}
