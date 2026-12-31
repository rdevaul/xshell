//! Subagents that run at the same time.
//!
//! The `delegate_task` calls of one response that come one after another
//! form a run. Each call of a run is evaluated in order as before: counted,
//! checked against the toolset and the policy, and decided. An approved
//! delegation is then deferred, with a placeholder result holding its place
//! in the history. When the run ends, its deferred delegations start
//! together, at most [`TurnLimits::max_parallel_subagents`] at once, and
//! their results replace the placeholders in call order, so the history is
//! the one they would have left running one after another.
//!
//! The subagents share the root turn's budget and cancellation. Their events
//! reach the parent's observer as they happen, each wrapped in
//! [`ExecutionEvent::Subagent`] under its own scope. Their approvals are put
//! to the observer's [`SharedApprover`] one at a time; aborting one subagent's
//! prompt stops the others and aborts the parent's turn.
//!
//! A subagent without a model of its own needs an adapter of its own to run
//! beside the others, built by [`TurnPolicy::model_factory`]. One whose
//! adapter cannot be built runs after the others, alone, on the parent's
//! adapter.
//!
//! [`TurnLimits::max_parallel_subagents`]: crate::TurnLimits::max_parallel_subagents

use super::{
    ApprovalAnswer, CancellationFlag, DelegateModel, Delegation, DelegationRequest, ExecutionEvent,
    SharedApprover, TurnObserver, TurnPolicy, parse_delegation, preserve_or_rollback_failed_turn,
    run_subagent, stub_unfinished_tool_calls, subagent_model,
};
use crate::budget::TurnBudget;
use crate::outcome::{ToolOutcome, ToolOutput};
use crate::{GateReason, Tool};
use anyhow::Result;
use async_trait::async_trait;
use futures_util::StreamExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use xshell_adapters::AgentAdapter;
use xshell_core::{ChatMessage, ToolCall};

/// The deferred delegations of one response.
pub(super) struct DelegationBatch {
    /// Whether this response's delegations may run at the same time.
    enabled: bool,
    /// For each call, the bounds of the run of consecutive `delegate_task`
    /// calls it belongs to; an empty range for any other call.
    runs: Vec<std::ops::Range<usize>>,
    pending: Vec<Deferred>,
}

/// An approved delegation waiting for the end of its run.
struct Deferred {
    /// The call's index in the response.
    index: usize,
    /// The subagent's number, which names it.
    number: usize,
    /// Where its placeholder sits in the history.
    slot: usize,
}

impl DelegationBatch {
    pub(super) fn new(
        calls: &[ToolCall],
        policy: &TurnPolicy,
        budget: &TurnBudget,
        observer: &dyn TurnObserver,
    ) -> Self {
        let delegates = |index: usize| calls[index].name == Tool::DelegateTask.name();
        let mut runs = vec![0..0; calls.len()];
        let mut start = 0;
        while start < calls.len() {
            if !delegates(start) {
                start += 1;
                continue;
            }
            let mut end = start + 1;
            while end < calls.len() && delegates(end) {
                end += 1;
            }
            runs[start..end].fill(start..end);
            start = end;
        }
        let enabled = budget.limits().max_parallel_subagents > 1
            && runs.iter().any(|run| run.len() > 1)
            && observer.shared_approver().is_some()
            && (policy.model_factory.is_some() || policy.subagent_models.is_some());
        Self {
            enabled,
            runs,
            pending: Vec::new(),
        }
    }

    /// Whether the delegation at `index` waits to run with the others of its
    /// run.
    pub(super) fn defers(&self, index: usize) -> bool {
        self.enabled && self.runs[index].len() > 1
    }

    /// Defer the approved delegation `call` at `index`, holding its place in
    /// `history` with a placeholder result.
    pub(super) fn defer(
        &mut self,
        index: usize,
        number: usize,
        call: &ToolCall,
        history: &mut Vec<ChatMessage>,
    ) {
        self.pending.push(Deferred {
            index,
            number,
            slot: history.len(),
        });
        history.push(ChatMessage::tool_result(call, String::new()));
    }

    pub(super) fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether deferred delegations wait and their run ends before `index`.
    pub(super) fn ends_before(&self, index: usize) -> bool {
        self.pending
            .first()
            .is_some_and(|first| self.runs[first.index].end <= index)
    }

    /// Answer every deferred delegation with `text` without running it, as
    /// when the turn stops before its run ends.
    pub(super) fn abandon(
        &mut self,
        calls: &[ToolCall],
        scoped: &[ToolCall],
        history: &mut [ChatMessage],
        observer: &mut dyn TurnObserver,
        text: &str,
        outcome: ToolOutcome,
    ) {
        for deferred in self.pending.drain(..) {
            let call = &calls[deferred.index];
            observer.emit(ExecutionEvent::ToolResult {
                call_id: scoped[deferred.index].id.clone(),
                name: call.name.clone(),
                result: text.to_owned(),
                outcome: Some(outcome),
                images: Vec::new(),
            });
            history[deferred.slot] = ChatMessage::tool_result(call, text);
        }
    }

    /// Run the deferred delegations, put their results in their places in
    /// `history` in call order, and report whether the user aborted the
    /// turn at one of their prompts.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run(
        &mut self,
        agent: &mut dyn AgentAdapter,
        calls: &[ToolCall],
        scoped: &[ToolCall],
        history: &mut [ChatMessage],
        cwd: &Path,
        policy: &TurnPolicy,
        budget: &TurnBudget,
        observer: &mut dyn TurnObserver,
    ) -> bool {
        let pending = std::mem::take(&mut self.pending);
        if observer.cancellation().is_cancelled() {
            self.pending = pending;
            self.abandon(
                calls,
                scoped,
                history,
                observer,
                "tool not run because the agent turn was cancelled",
                ToolOutcome::Cancelled,
            );
            return false;
        }
        let approver = observer.shared_approver();
        // Sort the delegations by what they can run on.
        let mut results: Vec<Option<Delegation>> = Vec::with_capacity(pending.len());
        let mut together = Vec::new();
        let mut alone = Vec::new();
        for (at, deferred) in pending.iter().enumerate() {
            results.push(None);
            let request = match parse_delegation(&calls[deferred.index], policy, deferred.number) {
                Ok(request) => request,
                Err(message) => {
                    results[at] = Some(Delegation::refused(message));
                    continue;
                }
            };
            match subagent_model(policy, request.kind) {
                Err(error) => {
                    results[at] = Some(Delegation::refused(format!(
                        "cannot start the subagent's model: {error:#}"
                    )));
                }
                Ok(Some(model)) if approver.is_some() => {
                    together.push((at, request, DelegateModel::Own(model)));
                }
                // Without a shared approver nothing runs together; the
                // model is built again when its turn comes.
                Ok(Some(_)) => alone.push((at, request)),
                Ok(None) => match (&approver, policy.model_factory.as_deref().map(|f| f())) {
                    (Some(_), Some(Ok(adapter))) => {
                        together.push((at, request, DelegateModel::ParentCopy(adapter)));
                    }
                    // No other adapter for the parent's model: this one
                    // borrows the parent's, after the others.
                    _ => alone.push((at, request)),
                },
            }
        }

        let mut aborted = false;
        if let Some(approver) = approver
            && !together.is_empty()
        {
            let cap = budget.limits().max_parallel_subagents.max(1);
            let siblings = Siblings {
                parent: observer.cancellation(),
                observer: Mutex::new(&mut *observer),
                approver,
                prompts: tokio::sync::Mutex::new(()),
                stop: CancellationFlag::default(),
                aborted: AtomicBool::new(false),
            };
            let finished: Vec<(usize, Delegation)> = {
                let siblings = &siblings;
                let runs = futures_util::stream::iter(together.into_iter().map(
                    |(at, request, model)| async move {
                        if siblings.stop.is_cancelled() {
                            return (at, not_started(&request));
                        }
                        let mut observer = SiblingObserver {
                            siblings,
                            request: None,
                        };
                        let delegation =
                            run_subagent(request, model, cwd, policy, budget, &mut observer).await;
                        (at, delegation)
                    },
                ))
                .buffer_unordered(cap)
                .collect::<Vec<_>>();
                // A cancellation of the turn reaches every subagent.
                let watch = async {
                    siblings.parent.wait().await;
                    siblings.stop.cancel();
                    std::future::pending::<()>().await;
                };
                tokio::select! {
                    finished = runs => finished,
                    // Never ready: `watch` waits forever once it has
                    // passed the cancellation on.
                    () = watch => Vec::new(),
                }
            };
            aborted = siblings.aborted.load(Ordering::Acquire);
            for (at, delegation) in finished {
                aborted |= delegation.aborted;
                results[at] = Some(delegation);
            }
        }
        for (at, request) in alone {
            let delegation = if aborted || observer.cancellation().is_cancelled() {
                not_started(&request)
            } else {
                let model = match subagent_model(policy, request.kind) {
                    Ok(Some(model)) => DelegateModel::Own(model),
                    Ok(None) => DelegateModel::Parent(&mut *agent),
                    Err(error) => {
                        results[at] = Some(Delegation::refused(format!(
                            "cannot start the subagent's model: {error:#}"
                        )));
                        continue;
                    }
                };
                run_subagent(request, model, cwd, policy, budget, observer).await
            };
            aborted |= delegation.aborted;
            results[at] = Some(delegation);
        }

        for (deferred, delegation) in pending.iter().zip(results) {
            let call = &calls[deferred.index];
            let output = delegation.map_or_else(
                || ToolOutput::new(ToolOutcome::Cancelled, "subagent not started"),
                |delegation| delegation.result,
            );
            // Jobs that ended since the root agent was last told, as after
            // any other tool.
            let result = if policy.agent_scope.is_none() {
                output.text + &budget.jobs().take_notices()
            } else {
                output.text
            };
            observer.emit(ExecutionEvent::ToolResult {
                call_id: scoped[deferred.index].id.clone(),
                name: call.name.clone(),
                result: result.clone(),
                outcome: Some(output.outcome),
                images: Vec::new(),
            });
            budget.record_tool_output(result.len());
            history[deferred.slot] = ChatMessage::tool_result(call, result);
        }
        aborted
    }
}

/// The result of a delegation that never started because the turn stopped
/// first.
fn not_started(request: &DelegationRequest) -> Delegation {
    Delegation {
        result: ToolOutput::new(
            ToolOutcome::Cancelled,
            format!(
                "subagent {} not started: the agent turn was stopped",
                request.name
            ),
        ),
        aborted: false,
    }
}

/// End the turn if the batch that just ran calls for it: aborted at one of
/// its prompts, or cancelled. `rest` are the calls after the batch, which
/// then never run.
#[allow(clippy::too_many_arguments)]
pub(super) fn after_batch(
    aborted: bool,
    rest: &[ToolCall],
    rest_scoped: &[ToolCall],
    history: &mut Vec<ChatMessage>,
    rollback_history: &[ChatMessage],
    observed_tool_activity: bool,
    observer: &mut dyn TurnObserver,
) -> Option<Result<()>> {
    let skip = |observer: &mut dyn TurnObserver| {
        for skipped in rest_scoped {
            observer.emit(ExecutionEvent::ToolSkipped {
                call_id: skipped.id.clone(),
                name: skipped.name.clone(),
            });
        }
    };
    if aborted {
        for skipped in rest {
            history.push(ChatMessage::tool_result(
                skipped,
                "tool execution aborted by user; agent turn stopped",
            ));
        }
        skip(observer);
        observer.emit(ExecutionEvent::TurnAborted);
        return Some(Ok(()));
    }
    if observer.cancellation().is_cancelled() {
        skip(observer);
        stub_unfinished_tool_calls(
            history,
            rest,
            "tool not run because the agent turn was cancelled",
        );
        preserve_or_rollback_failed_turn(
            history,
            rollback_history,
            observed_tool_activity,
            "agent turn cancelled during tool execution",
        );
        return Some(Err(anyhow::anyhow!(
            "agent turn cancelled during tool execution"
        )));
    }
    None
}

/// The parent's observer, shared by subagents that run at the same time.
struct Siblings<'p> {
    /// Only ever locked to emit one event, never across an await.
    observer: Mutex<&'p mut dyn TurnObserver>,
    approver: Arc<dyn SharedApprover>,
    /// Held while a prompt is open, so there is one at a time.
    prompts: tokio::sync::Mutex<()>,
    /// The parent turn's cancellation.
    parent: CancellationFlag,
    /// Stops every subagent: set when the parent turn is cancelled or one of
    /// them is aborted.
    stop: CancellationFlag,
    /// Whether the user aborted one of them at a prompt.
    aborted: AtomicBool,
}

impl Siblings<'_> {
    fn emit(&self, event: ExecutionEvent) {
        self.observer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .emit(event);
        // An observer cancels the turn when it cannot record an event, such
        // as a decision whose audit record failed. The subagent checks for
        // that before it acts, so it has to see it now.
        if self.parent.is_cancelled() {
            self.stop.cancel();
        }
    }
}

/// One subagent's view of the shared parent observer.
struct SiblingObserver<'s, 'p> {
    siblings: &'s Siblings<'p>,
    /// The subagent's `ApprovalRequested`, held until its prompt's turn
    /// comes, so a client sees the prompts one at a time.
    request: Option<ExecutionEvent>,
}

#[async_trait]
impl TurnObserver for SiblingObserver<'_, '_> {
    fn emit(&mut self, event: ExecutionEvent) {
        if matches!(event.innermost(), ExecutionEvent::ApprovalRequested { .. }) {
            self.request = Some(event);
            return;
        }
        if let ExecutionEvent::Subagent { event: inner, .. } = &event
            && **inner == ExecutionEvent::TurnAborted
        {
            self.siblings.aborted.store(true, Ordering::Release);
            self.siblings.stop.cancel();
        }
        self.siblings.emit(event);
    }

    fn cancellation(&self) -> CancellationFlag {
        self.siblings.stop.clone()
    }

    async fn approve(&mut self, call: &ToolCall, reason: GateReason) -> ApprovalAnswer {
        let request = self.request.take();
        let stop = &self.siblings.stop;
        let _prompt = tokio::select! {
            prompt = self.siblings.prompts.lock() => prompt,
            () = stop.wait() => return ApprovalAnswer::cancelled(),
        };
        if stop.is_cancelled() {
            return ApprovalAnswer::cancelled();
        }
        if let Some(request) = request {
            self.siblings.emit(request);
        }
        tokio::select! {
            answer = self.siblings.approver.approve(call, reason) => answer,
            () = stop.wait() => ApprovalAnswer::cancelled(),
        }
    }
}
