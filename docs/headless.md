# Headless runs

`xshell run` runs one agent turn without a terminal and reports how it ended.
It is meant for scripts: a build step, a CAD pipeline, or a supervisor that
starts many runs.

```sh
xshell run --limits relaxed --output jsonl "Export the bracket to STEP" > run.jsonl
echo "exit: $?"
```

## Requirements

Headless runs always go through `xshelld`. Set `session_fabric.enabled = true`
and start the daemon (see [session fabric](session-fabric.md)). The daemon
runs the turn, records it in the audit log, and applies its approval and limit
ceilings. If the client is killed, a turn in an ordinary session keeps
running in the daemon (an `--ephemeral` session ends with its client).

## Usage

```text
xshell [SHARED OPTIONS] run [--output text|jsonl] [--ephemeral | --durable] [--detach] [--approval-channel FD]
                            [--prompt-file FILE] [--attach FILE]... [PROMPT]
```

- **Prompt:** the positional argument, `--prompt-file FILE`, or stdin when
  neither is given and stdin is not a terminal.
- **Images:** `--attach FILE` (repeatable) attaches a PNG, JPEG, GIF or WebP
  file of at most 20 MiB to the prompt. The model profile needs
  `vision = true`; otherwise, or for a file that cannot be read, the run
  exits 2 before connecting. The daemon decodes each image, scales it to at
  most 1568 px on its longest edge and re-encodes it as PNG; an image it
  cannot decode also exits 2, and a session the run created for it is
  closed again. FILE is read by the client, relative to the directory
  `xshell` was started in, not `--cwd`. With `--session NAME` on an existing
  session, that session's own model must have `vision` too.
- **Session:**
  - By default, each run creates its own session, named `run-<time>-<id>`, which
    stays in the daemon afterwards.
  - `--session NAME` runs in that session instead, creating it if needed. An
    existing session keeps its own model and working directory.
  - `--ephemeral` uses a session that is removed when the run ends.
  - `--durable` creates the session durable: it is kept in the state directory and
    restored when the daemon restarts, so a later `run --session NAME` continues the
    same conversation, thinking blocks included. It applies only to a session the
    run creates, and a run that names an existing session with `--durable` warns
    that the session keeps its own persistence. Otherwise a run's session lasts as
    long as the daemon. Durable sessions count against
    `session_fabric.max_sessions` (256 by default) and are never removed
    automatically: a harness that makes one per run should close it when done
    (`//close` in the session, or a session client's `close` request). Its history,
    signed thinking included, is stored in the state directory, which the agent's
    file tools cannot read.
- **Shared options:** `--config`, `--profile`, `--provider`, `--model`,
  `--base-url`, `--api-key-env`, `--system-prompt`, `--session`, `--cwd`,
  `--approval`, `--approval-policy`, and `--limits` work as they do for interactive `xshell`,
  before or after `run`.
- **Output:** `--output text` (the default) prints the final answer on stdout
  and progress on stderr. `--output jsonl` prints one JSON object per line on
  stdout, as described below. In text mode, when stdout or stderr is a
  terminal, terminal control sequences are removed from what is written to
  it. Output to a pipe or a file is written exactly as it is.
- **Signals:** SIGINT or SIGTERM cancels the turn. The run still reports the
  outcome and exits with code 4.
- **Detaching:** `--detach` starts the turn and exits at once with code 0.
  With text output it prints the session name; follow the turn with the job
  commands below.

## Long-running jobs

A turn runs in the daemon whether or not a client follows it. These commands
act on one turn, named by `--turn` (the `turn_id` of the `run_started` line),
or on the latest turn of the session named by `--session`, so a job can
outlive the script that started it, and a restarted script can pick it up:

```sh
turn=$(xshell run --detach --output jsonl --approval auto --limits relaxed \
         "Render every part" | jq -r 'select(.event == "run_started") | .turn_id')
xshell status --turn "$turn"     # agent_running, ..., or finished
xshell wait --turn "$turn"       # follow to the end; exit code as for run
xshell result --turn "$turn"     # the outcome now, or exit 7 if still running
xshell cancel --turn "$turn"     # cancel and report (exit 4)
```

With text output, `run --detach` prints the session name, for
`--session NAME`.

- **Turns outlive the daemon.** When an agent turn ends, the daemon writes a
  record of it (outcome, failure reason, final answer, usage, and audit
  reference) under its state directory, before it reports the end. `result
  --turn` and `wait --turn` report a finished turn from that record when the
  daemon no longer has its events, for example after a restart, which also
  ends sessions that are not `durable`. They then print a warning and the
  `result` line, with the same exit code the turn had. The daemon keeps the
  256 most recent records. Turns in an `--ephemeral` session get no record:
  the session leaves nothing behind when it ends. A recorded answer longer
  than 64 KiB is cut; the session's history keeps all of it.
- **`--session` follows the journal.** The session forms report the latest
  turn the daemon's in-memory journal still holds, so after a restart they
  have nothing to report; use `--turn`.
- **`status --turn`** reports a finished turn as `finished`.
- **Local only.** Turns are looked up on the session host; a remote
  connection (`serve-stdio`) refuses the request.

- **`wait`** follows the turn to its end, replaying it from its first event in
  the session's journal. With `--session` and no turn active, it replays the
  last finished turn. SIGINT or SIGTERM stops waiting, leaves the turn
  running, and exits 7.
- **`result`** reports the last finished turn without waiting, or exits 7 if a
  turn is running.
- **`status`** reports the session's activity and exits 0.
- **`cancel`** cancels the active turn, follows it until it ends, and exits 4;
  it exits 1 if no turn is active.
- **Approvals:** `wait` denies approval prompts the same way `run` does. A
  detached turn's prompt waits until `wait` or an interactive client answers
  it, so `run --detach` in `ask` mode warns about this. Use `--approval auto`
  or `off` for unattended jobs.
- **Approving a detached turn:** approving a call takes the turn's approval
  key, which only the process that started the turn is given. With
  `--output jsonl`, `run --detach` prints it as `approval_key` on the
  `detached` line. Give it to `wait` on the approval channel (below). Keep
  it as you would a password for that turn: do not put it in a command
  line, an environment variable or a file. Without the key, `wait` and
  interactive clients can only deny the turn's prompts.
- **Daemon budgets:** the daemon runs at most `max_concurrent_turns` turns
  and keeps at most `max_sessions` sessions; a run beyond either exits 6.
  A detached turn holds its place until it ends, and each run's session is
  kept unless the run is `--ephemeral`
  (see [daemon budgets](session-fabric.md#daemon-budgets)).
- **Retention:** turns are replayed from the daemon's in-memory event
  journal, which keeps recent turns until its size bound evicts them and does
  not survive a daemon restart; a turn's outcome is kept as a record (above).
  The session and its conversation persist as its persistence mode allows.

## Approvals

Each call's outcome combines the approval mode with the daemon's approval
policy and, if given, the run's own (`--approval-policy FILE`); see
[approval policy](session-fabric.md#approval-policy). A run's policy can only
restrict the daemon's.

| `--approval` | Calls the policy leaves to the mode (shell commands, sensitive reads) |
|---|---|
| `off` | Denied by the daemon |
| `ask` (default) | Prompted: answered by the approval channel if there is one, otherwise denied |
| `auto` | Run, if the daemon's `max_approval` allows `auto`; otherwise lowered, with a warning |

A call that matches an `always_ask` entry of the policy is prompted in `auto`
too, and so is denied in a run with no approval channel.

Without `--approval` and `XSHELL_APPROVAL`, the mode is `[agent] approval` from
the configuration, and `ask` when that is unset too. A configuration that sets
`approval = "auto"` therefore applies to headless runs as well as interactive
ones; pass `--approval ask` to a run that must not inherit it. A
configuration that does not load is a usage error (exit code 2), not a
fallback to `ask`.

`[agent] approval` is what the client asks for. It is not a control: the
daemon lowers a request to its `max_approval`, as the table says, whichever
client sent it. What must hold for every client is set on the session host
(see [per-user executors](fabric-executor-design.md), §12).

**Approval channel.** `--approval-channel FD` (on `run` and `wait`) names a
file descriptor, 3 or above, that the run reads decisions from. For each
`approval_needed` event, write one line:

```json
{"call_id": "call_1", "decision": "approve"}
```

`decision` is `approve`, `deny`, or `abort` (deny and stop the turn). When
`wait` follows a turn that another process started, an approving line must
also carry that turn's key, as `"approval_key": "..."`; one line with the
key is enough for the rest of the turn. An approval without it is turned
into a denial, with the source `approval_key_missing`. A reply
for another call, an invalid line, or a closed channel denies the prompt;
after the channel closes, later prompts are denied too. Every decision is
reported in an `approval_decided` event whose `source` is `approval_channel`,
`no_approval_channel`, `approval_channel_closed`, `approval_channel_invalid`,
`approval_channel_mismatch`, `approval_key_missing`, or `interrupted`. The run also sends the
source to the daemon, which records it in the audit trail (`approval` on the
call's `tool_decision` record: `approval_channel`, or `no_approver` with the
source as its detail).

```python
import json, os, subprocess

read_fd, write_fd = os.pipe()
run = subprocess.Popen(
    ["xshell", "run", "--output", "jsonl", "--approval-channel", str(read_fd),
     "Export the bracket"],
    stdout=subprocess.PIPE, text=True, pass_fds=(read_fd,),
)
os.close(read_fd)
with os.fdopen(write_fd, "w") as channel:
    for line in run.stdout:
        event = json.loads(line)
        if event["event"] == "approval_needed":
            ok = event["name"] == "run_shell" and event["arguments"]["command"].startswith("yapcad ")
            channel.write(json.dumps({"call_id": event["call_id"],
                                      "decision": "approve" if ok else "deny"}) + "\n")
            channel.flush()
```

## Exit codes

| Code | Outcome | Meaning |
|---|---|---|
| 0 | `completed` | The turn finished |
| 0 | `detached` | `run --detach` started the turn and left it running |
| 1 | `failed` | The turn failed for another reason (provider error, for example) |
| 2 | `usage` | The command line or configuration is invalid |
| 3 | `budget_exhausted` | A turn limit ran out |
| 4 | `cancelled` | The turn was cancelled, by a signal or another client |
| 5 | `approval_denied` | The turn failed after the run denied an approval |
| 6 | `unavailable` | Try again later: the daemon could not be reached, required auditing failed, or a [daemon budget](session-fabric.md#daemon-budgets) is spent |
| 7 | `running` | The turn is still running (`result`, or an interrupted `wait`) |

`run --detach` and `status` exit 0. A `--turn` ID the daemon does not know
(it never ran here, or its record is no longer kept) exits 2.

## JSON Lines schema (version 1)

Every line is an object with an `event` field. Apart from any `warning`
lines, the first line of a run is `run_started`, and the last is `result`; both carry `schema: 1`. Fields that
would be empty are left out. Events from a subagent carry an `agent` field
naming it.

New event types and new optional fields may be added without changing the
schema version; consumers should ignore what they do not recognise. An
incompatible change increments `schema`.

| Event | Fields | Meaning |
|---|---|---|
| `run_started` | `schema`, `session`, `session_id`, `turn_id`, `limits_profile` | The turn was accepted |
| `turn_started` | `approval`, `limits`, `requested_approval`?, `requested_limits`? | The daemon started the turn with this approval mode and these limits; the `requested_*` fields appear when it lowered what was asked |
| `text` | `text` | Streamed response text |
| `assistant_message` | `content`, `tool_calls`, `finish_reason`?, `reasoning`?, `usage`? | One complete model response; `reasoning` is the readable reasoning the provider reported, such as an Anthropic profile's summarized thinking; `usage` is the response's token counts (`input`, `output`, `cache_read`, `cache_write`, `cache_write_1h`?), as in [Usage](#usage) |
| `auto_continued` | `reason` | The turn continued automatically after an unfinished response. `tool_call_cut_off` means the output token limit stopped a response during a tool call: the call was not run, the response was dropped, and the model was told to make smaller calls |
| `tool_requested` | `call_id`, `name`, `arguments` | The model asked for a tool |
| `approval_needed` | `call_id`, `name`, `arguments`, `reason`? | A gated call needs a decision |
| `approval_decided` | `call_id`, `decision`, `source` | The run's own decision on that call |
| `tool_decision` | `call_id`, `decision`, `basis`? | The decision the daemon applied, and what made it (`basis.kind`: `entry`, `not_listed`, `uncheckable_command`, `mode_default`, `not_in_toolset`, `turn_limit`, `blocked_path`; see [auditing](auditing.md#turn-authority-and-decision-basis)) |
| `tool_skipped` | `call_id`, `name` | A call not evaluated because the turn was aborted |
| `tool_result` | `call_id`, `name`, `result`, `outcome`, `images`? | A tool's output and how the call ended. `outcome` is `ok` (the tool ran to its end; a shell command that exits nonzero is `ok`, with its status in `result`), `error` (it failed), `refused` (not run: denied, blocked, not offered to this agent, or beyond a limit), `cancelled` and `timed_out` (xshell stopped it), or `unknown` (xshell stopped waiting and cannot tell whether it took effect). Go by `outcome`, not by the words in `result`, which a tool's own output can imitate; it is absent only from a session host older than protocol 41. `images` lists the images a `view_image` call returned (hash, media type, dimensions, size and label, not the bytes) |
| `provider_retry` | `attempt`, `limit`, `delay_ms`, `reason` | A request to the model failed for a reason that may pass (a timeout, a dropped connection, a response cut off, a rate limit, a server fault) and will be sent again after `delay_ms`. `attempt` counts from 1 since the last response, up to the turn limit `provider_retries`. Text the failed request produced is not part of the answer. `reason` can quote the provider |
| `credential_refreshed` | `profile`, `reason` | The session host ran the profile's `api_key_command` and got a new credential. `reason` is `initial`, `expired` (the profile's `api_key_ttl` passed) or `rejected` (the endpoint answered 401). The credential is never included |
| `history_compacted` | `report` | The conversation the model sees was shortened. `report.kind` is `client` when xshell shrank its history to fit its budget, and `provider` when the provider summarized the earlier conversation on its side; the report then carries `tokens_before` and `tokens_after`, the prompt size around the summary, and xshell's stored history is unchanged |
| `subagent_started` | `subagent`, `task`, `tools`, `model`? | A `delegate_task` call started a subagent; `model` names its model when it is not its parent's |
| `subagent_finished` | `subagent`, `outcome`, `message`? | That subagent ended |
| `turn_aborted` | | The turn was aborted at an approval |
| `cancel_requested` | | The client asked the daemon to cancel the turn |
| `detached` | `approval_key` | `run --detach` left the turn running; the key approves its calls |
| `status` | `schema`, `session`, `session_id`, `activity`, `turn_id`? | The output of `status`; `activity` is `idle`, `agent_running`, `agent_waiting_approval`, `agent_stopping`, `interactive_process`, or, for `status --turn` on a finished turn, `finished` |
| `warning` | `message` | Something worth knowing that did not end the run |
| `turn_completed` | | The turn finished |
| `turn_failed` | `message`, `reason`? | The turn failed; `reason` is `budget_exhausted` or `audit_unavailable` when known |
| `turn_cancelled` | | The turn was cancelled |
| `result` | `schema`, `outcome`, `exit_code`, `answer`, `message`?, `session`?, `session_id`?, `turn_id`?, `tool_calls`, `approvals_denied`, `usage`?, `audit`? | How the run ended; `answer` is the final text of the main agent. `usage` and `audit` are described below |

A run that fails before its turn starts (bad configuration, no daemon) prints
only a `result` line. `wait` and `result` print the replayed turn's events,
starting at `turn_started`, followed by a `result` line.

### Usage

`usage` in the `result` line reports what the turn used against each of its
limits, counted by the daemon across the turn and its subagents. Each
measure has an `assurance`: `enforced` means the engine counted it and
would have stopped the turn at the limit; `measured` means a provider
reported it and no limit applies; `unavailable` means it is not known.
`tokens` is `enforced`, with a `limit`, when the turn's limits set `tokens`.

```json
"usage": {
  "model_rounds":      {"used": 3, "limit": 128, "assurance": "enforced"},
  "tool_dispatches":   {"used": 5, "limit": 256, "assurance": "enforced"},
  "tool_output_bytes": {"used": 18234, "limit": 8388608, "assurance": "enforced"},
  "wall_time_ms":      {"used": 41210, "limit": 3600000, "assurance": "enforced"},
  "tokens":            {"input": 2210, "output": 1874, "cache_read": 48120,
                        "cache_write": 6031, "assurance": "measured"}
}
```

*Model rounds* are provider requests, including automatic continuations;
*tool dispatches* are evaluated tool calls, whether run, denied, or refused.

*Tokens* are the providers' own counts, summed over every model response in
the turn and its subagents:

- `input` is input that was neither read from nor written to a prompt
  cache, so the prompts' full size is `input + cache_read + cache_write`.
- `cache_write_1h` appears when some cache writes used the one-hour
  lifetime, which is billed at a higher rate.
- `unreported_responses` appears when some responses came from a provider
  that reported no usage, so the counts miss them.
- A response that began and then failed is counted too, with the tokens
  its provider had reported by then: a response cut off during a tool call,
  or a stream that broke and was retried. A request that failed before the
  provider answered counts for nothing.
- `limit` appears when the turn has a token limit. It applies to
  `input + output + cache_read + cache_write`.
- `last_prompt` is the prompt of the root agent's last request that reported
  usage, `input + cache_read + cache_write`: how much of the model's context
  window the conversation takes up. Unlike the sums, it counts the
  conversation once however many requests the turn made, and leaves out
  subagents, whose conversations are their own.

With no report at all, `tokens` is `{"assurance": "unavailable"}`. The
Anthropic provider always reports usage. OpenAI-compatible servers report it
only when they send a `usage` object in the stream. xshell does not compute
a cost: prices vary by model and by gateway, so a runner applies its own
price table to these counts.

### Audit reference

The JSONL stream is a presentation of the turn, not evidence of it: it is
rendered by the client and can be replayed or cut short. When the daemon
audits, the `result` line says where the turn's signed records are:

```json
"audit": {
  "audit_session_id": "6f0c…",
  "first_sequence": 41,
  "last_sequence": 58,
  "record_hash": "9d2e…"
}
```

The records from `first_sequence` (the turn's `input`) to `last_sequence`
(its `turn_finished`, whose hash is `record_hash`) in that audit session are
the turn's. `first_sequence` is left out when the audit connection was
replaced during the turn. `audit` is absent when auditing is off, or when
the daemon could not record the end of the turn. See
[auditing](auditing.md#turn-authority-and-decision-basis).

## Examples

Run and act on the outcome in a shell script:

```sh
if answer=$(xshell run --ephemeral "Summarise build.log"); then
  printf '%s\n' "$answer" > summary.txt
else
  echo "run failed with exit code $?" >&2
fi
```

Read the event stream from Python:

```python
import json, subprocess

run = subprocess.run(
    ["xshell", "run", "--output", "jsonl", "--limits", "relaxed",
     "Export the bracket to STEP and render it"],
    capture_output=True, text=True,
)
events = [json.loads(line) for line in run.stdout.splitlines()]
result = events[-1]
print(result["outcome"], result["answer"])
for event in events:
    if event["event"] == "tool_requested":
        print("tool:", event["name"], event["arguments"])
```
