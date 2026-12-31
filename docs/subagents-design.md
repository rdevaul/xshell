# Subagents: design and staged plan

Status: steps 1–3 **implemented** — per-agent toolsets and scoped tool-call
identities (#83), the shared whole-turn budget (#84), and the blocking
`delegate_task` tool (#86) — and [parallel subagents](#parallel-subagents):
the `delegate_task` calls of one response run at the same time. Step 4, child
sessions, is design only and waits on protocol version negotiation and the M2
authorization contract.

This document assesses what the xshell harness needs in order to create and
manage subagents — agents started by another agent to do a bounded piece of
work — and proposes a staged path that converges with FutureShell FS5
(agent tasks) rather than inventing a second agent-lifecycle model.

## Goals and non-goals

Goals:

- An agent can hand a bounded task to a child agent and receive its result.
- A child never has more authority than its parent: same or narrower tools,
  same or stricter approval, same sensitive-path policy, cwd inside the
  parent's policy root.
- Every child action is attributable in events and in the audit trail, and
  approvals for child actions reach the human attached to the parent.
- Cancellation, failure recording, and recovery keep the guarantees M1
  established for ordinary turns (D2: core correctness is unconditional).
- Total work per user request stays bounded no matter how agents nest.

Non-goals for this plan:

- Cross-host subagents (a daemon acting as a client of another daemon).
  That belongs to FS6.
- External agent runtimes (Hermes, Codex, …). Those arrive through the FS5
  connector contract; this design should become its `xshell-session`
  connector, not a competitor to it.
- Token or cost budgets. Adapters do not report usage yet; see
  [Budgets](#budgets).

## What the harness already provides

| Existing piece | Where | Why it matters for subagents |
|---|---|---|
| One shared agent loop | `run_agent_turn`, `crates/xshell-execution/src/engine.rs` | A subagent is the same call with its own history, adapter, and policy; no second loop |
| `TurnObserver` trait | `engine.rs` | A child observer can wrap the parent's to tag events and forward approvals |
| `CancellationFlag` | `engine.rs` | Checked before every provider request and around every tool; sharing the parent's flag cascades cancel |
| Approvals keyed by `(turn_id, call_id)`, pending set | `crates/xshell-session/src/execution.rs` | The daemon can already hold several pending approvals |
| Bounded tool output (64 KiB) | `crates/xshell-execution/src/tools.rs` | A child's final answer cannot flood the parent context |
| Sessions with model, cwd, history, journal, audit stream, persistence, detach | `xshell-session` | Almost everything a background agent needs |
| `ApprovalPolicy::clamp_to` | `engine.rs` | The pattern for "a child may ask for less, never more" |

## Gaps

1. **No tool registry.** Tools were a fixed list (`definitions()`), a fixed
   dispatch `match`, and name-based gating. A subagent needs a per-agent
   toolset: a read-only child, a child without the spawn tool (depth cap),
   and the spawn tool itself. *Addressed by step 1.*
2. **Tool-call identities collide.** The Ollama adapter synthesizes
   `ollama-call-{n}`, restarting at 0 for every response; the OpenAI adapter
   falls back to `openai-call-{n}` when a server omits ids. Within one turn
   the same id already appears more than once in events and audit records,
   and a parent and child would contend for the same approval key.
   *Addressed by step 1.*
3. **The engine cannot build a child adapter.** It receives a constructed
   adapter; a child that uses another model profile needs a resolver from
   profile name to binding, resolved where credentials live (the daemon in
   fabric mode). *Addressed* by subagent models: the session's binding names
   the models its subagents run on, and the daemon builds their adapters
   (see [Subagent models](#subagent-models)).
4. **Events carry no agent identity.** `ExecutionEvent`, `SessionEventKind`,
   and `AuditEvent` need an agent path. The audit format must keep adding
   fields with `skip_serializing_if` so earlier records re-hash unchanged.
   *Addressed by step 3* with a wrapper event and bracketing audit records
   rather than a per-event field; see
   [Events, audit, and protocol](#events-audit-and-protocol).
5. **Budgets multiply.** Each `run_agent_turn` permitted 64 steps; nesting
   made that 64 × 64. *Addressed by step 2.*
6. **Sequential tool execution.** Parallel children need concurrent dispatch
   of calls within one response and an approval queue in the CLI that names
   the requesting agent. *Addressed* for `delegate_task`: consecutive
   delegations in one response run together, and their prompts are put one at
   a time, each naming its subagent (see
   [Parallel subagents](#parallel-subagents)). Other tools still run one after
   another.
7. **Recovery is per session.** If the daemon dies mid-turn, the in-flight
   marker names only the parent operation; recovery text must say a child
   was running and what it was allowed to do. *Open:* a subagent runs inside
   its parent's operation, so recovery reports the parent's operation as
   `outcome_unknown` without naming the subagent.
8. **Two execution paths.** Standalone (`LocalObserver`) and daemon
   (`DaemonObserver` plus the CLI follower) each render, audit, and approve.
   Every subagent UI change is made twice until the standalone path is
   collapsed into the daemon path behind a `SessionBackend` trait (see the
   2026-11-05 review). *Open:* step 3 was implemented in both paths.
9. **Protocol lockstep.** `SESSION_PROTOCOL_VERSION` must match exactly, so
   new event variants force simultaneous upgrades on all connected hosts.
   *Closed at version 37:* client and daemon agree on a version in the range
   both speak, and a new event or request no longer forces every host to
   upgrade at once ([session fabric](session-fabric.md)).

## Design

### Authority model

A child's authority is the intersection of its parent's authority and its
request:

| Dimension | Rule |
|---|---|
| Tools | `child.tools ⊆ parent.tools`; the spawn tool is removed unless depth allows another level |
| Approval | `child.approval = requested.clamp_to(parent.approval)` |
| Sensitive paths | Inherited unchanged; a child cannot remove patterns |
| Working directory | The parent's cwd. Read-only tools are confined beneath it by M1.3's prepared walk, and sensitivity is judged on absolute paths, so a child sees exactly the parent's file policy |
| Model | Any profile the parent's daemon could resolve; credentials never cross the protocol |
| Budget | Drawn from the root turn's shared budget, never a fresh one |

Under the M2 authorization contract, "actor" in the operation request becomes
the agent path (`root/delegate-1/...`), so a child's request is authorized by
the same interface as any other dispatch (D3).

### Tool-call identity (step 1)

Provider-issued ids stay untouched in conversation history, because some
providers validate the ids they get back (length or alphabet limits). The
engine derives a separate **scoped id** that is used everywhere outside the
provider conversation: execution events, approval prompts and replies, and
audit records.

- Within a turn, the first occurrence of a provider id keeps it; a repeat
  becomes `id~2`, `id~3`, …; an empty id becomes `call~N`.
- An agent with a scope (`TurnPolicy::agent_scope`) prefixes every scoped id
  with `scope/`, so ids from different agents in one root turn never
  collide. The root agent has no scope, so single-agent ids are unchanged
  unless they repeat.

The scoped id is the only id a client or auditor sees, so it is the approval
key and the audit correlation key. The provider id appears only in history.

### Toolsets (step 1)

`ToolSet` is a small value type over a closed `Tool` enum (`read_file`,
`list_directory`, `run_shell`, since step 3 `delegate_task`, and later
`view_image`).
`TurnPolicy::tools` selects which tools are **advertised** to the model and
which are **dispatchable**. A call to a tool outside the set — including a
hallucinated tool name — is answered with a tool error without approval or
execution, and does not count as observed tool activity, so a turn containing
only such calls can still be rolled back. The default set is every tool, so
since step 3 every agent is offered `delegate_task`; `ToolSet::read_only()`
holds the read-only built-ins: `read_file`, `list_directory` and
`view_image`.

The enum stays closed on purpose: adding the delegate tool in step 3 was one
variant, and keeping dispatch exhaustive lets the compiler find every place
that must handle it. Compiled-in [tool providers](tool-providers.md) now add
tools beside the enum without opening it: a `ToolSet` also holds provided
tools from one fixed registry. A dynamic registry can replace it when FS5
connectors need runtime-registered tools. Further agent tools, such as `update_handoff`
and `report_goal` from the [XSHELL.md proposal](xshell-md-continuity.md),
must be removed from every subagent toolset the way `delegate_task` is.

### Delegation (step 3): blocking child turns

A `delegate_task` tool:

```json
{"task": "…", "tools": "read_only" | "inherit"}
```

runs a nested turn (`run_agent_turn_with_budget`, boxed because it recurses)
with:

| Aspect | Child receives |
|---|---|
| History | A fresh one: the default system prompt plus subagent instructions, then `task` as its user message |
| Model | The session's subagent model for its tools, if it names one (see [Subagent models](#subagent-models)); otherwise the parent's adapter, reused, since the parent is not using it while a tool runs |
| Tools | `read_only` (the default): the parent's read-only tools (`read_file`, `list_directory`, `view_image`, and read-only provided tools). `inherit`: the parent's tools, provided tools included. Either never exceeds the parent's set and loses `delegate_task`, so depth is 1 |
| Turn context and images | Neither: the child does not get the text a context provider added to the parent's system prompt, nor the images attached to the parent's message |
| Approval, sensitive paths, compaction | The parent's, unchanged |
| Budget and cancellation | The root turn's, shared |
| Scope | `<parent-scope>/delegate-<n>`, so its call ids are `delegate-<n>/<id>` |

A `SubagentObserver` wraps every child event in `ExecutionEvent::Subagent`
for the parent observer and forwards approvals to it, so the human attached
to the parent decides them under the child's scoped call id. The parent
observer brackets the child with `SubagentStarted` and `SubagentFinished`.
The child's final assistant message is the tool result (truncated like any
tool output); its transcript reaches the parent only as events and audit
records, never the parent's history.

**Gating.** `delegate_task` is not gated itself. The child can never exceed
the parent's authority (its tools are a subset, its approval policy is the
parent's), so every gated action the child attempts is approved on its own,
exactly as if the parent had attempted it. Under `off`, a child's shell calls
are denied just as the parent's would be. A start-of-delegation prompt would
add a decision without adding protection.

**Outcomes.** The parent records the delegation as executed tool activity, so
its turn is never rolled back over a child's effects. The tool result states
the outcome: the answer when `completed`, otherwise a sentence for
`budget_exhausted`, `cancelled`, `failed`, or `aborted`. When the user answers
`q` to one of the child's prompts, the child stops and the parent's turn is
aborted too, with its remaining calls skipped, as for one of its own tools.
Budget exhaustion in the child also leaves the parent unable to continue,
since the budget is shared.

**Rendering and audit.** Both CLI paths tag child output with
`[delegate-<n>]`, show the child's tool requests, prompts, and results, and do
not stream the child's text, whose answer arrives as the tool result. The
audit trail gains `SubagentStarted` and `SubagentFinished` (audit format 5,
audit protocol 6); every record between them belongs to the child, and its
tool-call ids carry the scope. The session protocol was version 14 at
step 3.

**Parallel children.** Several delegations in one response run at the same
time; see [Parallel subagents](#parallel-subagents).

### Parallel subagents

The `delegate_task` calls of one response that come one after another form a
run, and a run's subagents run at the same time:

- **Order.** Every call of the response is still evaluated in order: counted
  against the budget, checked against the toolset and the policy, and decided.
  An approved delegation in a run of two or more is then deferred, with a
  placeholder holding its place in the history. When the run ends (at the next
  other call, or at the end of the response), its subagents start together,
  and their results replace the placeholders, so the history is the one
  running them one after another would have left. Their `tool_result` events
  follow, in call order, once the whole run is done. Other calls keep their
  order and semantics; a delegation alone in its run runs as before.
- **The cap.** At most `max_parallel_subagents` run at once (a turn limit,
  default 4, in every limit profile and clamped by the daemon's
  `max_limits`); the rest start as others finish. At 1, delegations run one
  after another, exactly as before parallel subagents existed.
- **Models.** A subagent with a model of its own from the session's subagent
  models already has an adapter of its own. One that would reuse its parent's
  adapter cannot share it with the others, so it gets another adapter for the
  parent's model from `TurnPolicy::model_factory` (both execution paths build
  it from the same configuration as the parent's). A subagent whose adapter
  cannot be built runs after the others, alone, on the parent's adapter.
- **Events.** Each subagent's events reach the parent observer as they happen,
  wrapped in `Subagent { agent, .. }` and bracketed by its own
  `SubagentStarted` and `SubagentFinished`; the brackets of a run interleave.
- **Approvals.** Children put their prompts through the observer's
  `SharedApprover`, which answers without borrowing the observer, so the
  others' events keep flowing while a prompt waits. Prompts are serialised:
  a child's `ApprovalRequested` is held until no other prompt is open, then
  emitted, then put. A client therefore sees one prompt at a time, each under
  its child's scoped call id. An observer without a `SharedApprover` gets its
  delegations run one after another.
- **Abort.** `q` at one child's prompt aborts that child, stops the others
  (they end `cancelled`, and those not started yet never start), and aborts
  the parent's turn, with the response's remaining calls skipped.
- **Budget.** Every child draws from the root turn's one budget, whose
  counters are shared atomically. When one exhausts it, each of the others
  stops at its next provider request or tool call and reports
  `budget_exhausted`; a request already in flight is not cut short.
- **Cancellation.** The turn's cancellation reaches every running child. An
  observer that cancels the turn while recording an event (the daemon does
  when an audit record fails) stops the child that emitted it before it acts,
  as in a sequential turn.
- **Audit.** Records of different children interleave, so a record no longer
  belongs to a child because it falls between that child's start and finish.
  Tool records name their child by their scoped call id; `agent_response`,
  `auto_continued`, `history_compacted` and `credential_refreshed` records
  carry an `agent` field (audit format 18, audit protocol 19). The explorer
  places each record by the child it names. `max_parallel_subagents` is
  session protocol 46; an older daemon ignores it and runs children one at a
  time.

### Subagent models

A session's model binding may name the models its subagents run on
(`ModelBinding::subagents`, session protocol 39): `default` for every
subagent, and `inherit` for one given its parent's tools. An acting subagent
without an `inherit` model uses `default`, and a subagent with neither
reuses its parent's adapter. So an operator can, for example, send
read-only research to a small local model and keep acting work on a model
trusted with tools.

The model is fixed by the session, not chosen by the agent: `delegate_task`
has no model argument. In the engine, `TurnPolicy::subagent_models` is a
`SubagentModels` source, asked for a model when a delegation starts, by the
kind of tools the subagent was given. The daemon's source builds the
adapter from the binding with the host's own credential routes, which
checked every subagent binding when the session was created or updated and
again when the turn started, and compacts the subagent's history for its
model. A subagent on a model that does not take images is not offered
`view_image`. A source that cannot build the model refuses the delegation
with a tool error, and no subagent starts.

`SubagentStarted` names the model (`model`, absent when it is the parent's)
in events and in the audit trail (audit format 15, audit protocol 16). The
subagent's tokens count toward the root turn's usage as before; a turn's
`last_prompt`, the size of the conversation in the context window, comes
from the root agent's requests only.

### Child sessions (step 4)

For background or persistent agents, a child is a daemon session with
`parent: {session_id, turn_id, call_id}`. Parent tools `spawn_agent`,
`send_to_agent`, `wait_agent`, `list_agents`, and `cancel_agent` map onto
existing coordinator operations (create, submit, events, cancel). This
reuses detach, replay, per-child audit streams, and durability. New work:
generated child names, ephemeral children closed with their parent,
`//sessions` grouping, approval routing to the parent's controller, parent
link records in the audit trail, and budgets across parent and children.
This is designed as FS5's `xshell-session` connector so its lifecycle
(one-shot, managed, persistent) follows the FS5 vocabulary.

### Budgets

A root turn owns one budget, shared by reference with every descendant:
model rounds, tool dispatches, child starts, and wall time.

Step 2 implements this as `TurnLimits` (on `TurnPolicy`) and `TurnBudget`
(clones share atomic counters) in `xshell-execution`:

| Limit | Default | Counts | On exhaustion |
|---|---|---|---|
| `provider_requests` | 128 | Every provider request, including auto-continues and the overflow retry | Turn fails before the request |
| `tool_calls` | 256 | Every evaluated call: approved, denied, or refused by toolset | This and the remaining calls in the response are answered with a refusal; turn fails |
| `tool_calls_per_response` | 64 | Calls in one response | Calls past the limit are refused; the turn continues so the model can resend |
| `wall_time` | 60 min | Elapsed time since the root turn started | Checked before every request and call, and enforced during provider requests and approval waits; a running tool is bounded by its own timeout |
| `shell_timeout` | 60 s | One `run_shell` call | The command's process group is killed and the call reports the timeout |
| `auto_continues` | 2 | Automatic continuations per agent, including one after a response cut off by the output token limit. A continuation after a background job ends is not counted | The turn ends with the response it has; a cut-off response fails the turn |
| `tool_output_bytes` | 8 MiB | Bytes of tool results returned to the model | The crossing result is kept; the turn fails at its next request or call |
| `provider_retries` | 6 | Retries in a row of a provider request that failed for a transient reason | The turn fails with the last error |
| `tokens` | none | Tokens the providers report: input, output, cache reads and cache writes. A response that failed after it began is counted too | The crossing response is kept; the turn fails at its next request or call. A response with no usage also fails the turn |

The defaults are the built-in `default` profile; limit profiles are
configurable, and the daemon clamps them to its `max_limits`
([session fabric](session-fabric.md#turn-budget)).

Exhaustion fails the turn with a typed `BudgetExhausted` error and follows the
usual failure rules: rolled back if no tool ran, otherwise kept with an
execution record. `run_agent_turn` builds a fresh budget from the policy;
`run_agent_turn_with_budget` lets a child draw from its root's budget and
ignores the child policy's own limits.

Exhaustion inside a subagent is reported as the subagent's
`budget_exhausted` outcome, and the parent then fails on its own next charge
because the budget is shared. Daemon-wide budgets (concurrent turns and
sessions) have landed (#120); a session's budget across turns, from F10
(#60), remains open. Token and cost limits wait for usage reporting from adapters
(`AgentEvent` carries only text deltas today); until then budgets count
requests, calls, and time, never cost.

### Events, audit, and protocol

As implemented in step 3:

- `ExecutionEvent` gained `SubagentStarted { agent, task, tools }`,
  `Subagent { agent, event }` (a wrapper around every event the subagent
  emits), and `SubagentFinished { agent, outcome, message }`, with
  `innermost()` / `into_innermost()` to unwrap. A wrapper was chosen over an
  optional agent field on every variant so existing variants and their
  consumers stay unchanged.
- The daemon registers a subagent's approval from the innermost
  `ApprovalRequested`, under the subagent's scoped call id, so the existing
  `approve` request works unchanged.
- Both CLI paths, and the session redraw on switch (`backlog.rs`), tag
  subagent output with `[delegate-<n>]` and leave the subagent's streamed text
  to arrive as the tool result.
- `AuditEvent` gained `SubagentStarted` and `SubagentFinished`. At step 3
  subagents ran one at a time, so every record between them belonged to the
  subagent; its tool-call ids also carry the scope. Since subagents can run
  at the same time, records are tagged by agent scope instead (see
  [Parallel subagents](#parallel-subagents)).
- Versions at step 3: session protocol 14, audit protocol 6, audit format 5.

Protocol version-range negotiation, which the review asked for before step 4,
landed at session protocol 37: a child-session protocol can be added as new
requests and events without forcing every connected host to upgrade at once.

## Staged plan

| Step | Deliverable | Depends on | Exit evidence | Status |
|---|---|---|---|---|
| 1 | `ToolSet` on `TurnPolicy`; scoped tool-call ids in events/approvals/audit | — | Unoffered and unknown tools are refused without approval or execution; repeated provider ids get distinct scoped ids; scoped approvals round-trip; history keeps provider ids | Done (#83) |
| 2 | Whole-turn shared budget (part of M1.4) | — | Nested and sequential steps draw from one budget; exhaustion reported truthfully | Done (#84) |
| 3 | `delegate_task` blocking child turn, both execution paths | 1, 2; ideally the `SessionBackend` collapse | Child cannot exceed parent tools/approval/paths; cancel cascades; approvals reach the parent's human; child transcript audited; depth 1 enforced | Done (#86), without the `SessionBackend` collapse |
| 4 | Child sessions as the FS5 `xshell-session` connector | 3, protocol version range, M2 operation contract | Detached children survive controller disconnect; closing a parent closes ephemeral children; recovery names interrupted children | Planned |

## Open questions

- Should a child's transcript be retained in operational history (visible
  via `//history`) or only in the audit trail?
- Should approval of `delegate_task` under `ask` pre-authorize some of the
  child's read-only work, or should every child gate apply independently?
  (Step 3 answers: delegation is not gated, and every child gate applies
  independently.)
- What is the default per-root-turn budget for personal profiles, and is it
  user-configurable per model profile? (Answered since: limit profiles are
  configurable and chosen with `--limits` or `//limits`, capped by the
  daemon's `max_limits`; they are not tied to a model profile.)
