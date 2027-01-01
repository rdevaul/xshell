# xshell

**A persistent, network-transparent workspace for humans, AI agents, shells,
and full-screen terminal tools.**

Most agentic shell tools are local chat loops: the conversation belongs to one
terminal, remote machines are separate SSH worlds, and long-running work ends
when the client disconnects. xshell makes the **named session** the durable unit
of work instead. A session carries its agent conversation, model binding,
working directory, execution state, and interactive process. Sessions can live
on this machine or another host and are selected through the same interface.

At one prompt you can:

- describe work in natural language and let an agent use bounded tools;
- prefix input with `$` when you want the ordinary shell directly;
- run pagers, TUIs, and full-screen programs in detachable PTYs;
- leave your full screen editor running while you switch sessions or hosts, or 
  disconnect while a daemon-owned agent turn continues;
- choose a different local or hosted model for each session and machine; and
- enforce host-local approval policy and produce tamper-evident audit records
  at the point where execution occurs.

```text
                         one session catalog and switcher
                                      │
               ┌──────────────────────┴──────────────────────┐
               │                                             │
        Unix socket                                     SSH stdio tunnel
               │                                             │
    xshelld on this host                           xshelld on another host
      ├─ named sessions                              ├─ named sessions
      ├─ local/cloud model                           ├─ different model
      ├─ tools and PTYs                              ├─ tools and PTYs
      └─ audit boundary                              └─ audit boundary
```

xshell is not yet a POSIX shell or a drop-in login-shell replacement. It is a
working alpha of the session and execution fabric needed to become one.

## Two environments, one product

xshell has two equal design goals:

- **A convenient daily driver for personal work and home labs:** quick setup,
  user-selected models, ordinary shell access, and dependable local and remote
  sessions with little approval friction for explicitly trusted work.
- **Deployable infrastructure for controlled information environments:** AI and
  programmatic workloads governed by protected administrative policy, approved
  data destinations, enforced execution boundaries, and protected audit evidence,
  including the requirements of a particular ITAR/CUI deployment.

The development plan keeps one modular codebase, a shared execution lifecycle,
and common tool semantics. Deployment profiles will select authority and required
guarantees; execution providers will enforce them. Personal policy can grant broad
authority through the same authorization path that controlled policy restricts.
Reliable cancellation, truthful failure records, bounded operations, and recovery
are requirements for both environments.

Personal and controlled distributions may ship different component sets,
cryptographic implementations, and qualification schedules. Personal releases
can advance independently of controlled qualification. A controlled profile must
be protected from client or workload overrides, and changing profiles must not
strip restrictions from existing data. A permanent `ITARxshell` source fork is
not planned.

**These deployment profiles are architectural goals, not implemented compliance
modes.** The current alpha runs with its user's authority and is not an adequate
enforcement boundary for a controlled-data production deployment. The
[design, security, and usability review](docs/xshell-design-security-usability-review.md)
records known limitations and corrections. The
[development roadmap](docs/xshell-development-roadmap.md) defines shared fixes,
daily-driver milestones, and the separate controlled-deployment acceptance gates.

## What works today

| Area | Current capability |
|---|---|
| Agent loop | Streaming Ollama and OpenAI-compatible Chat Completions, including OpenRouter; tool calling bounded by a whole-turn budget of provider requests, tool calls, calls per response, elapsed time, shell-command time, and bytes of tool output, chosen with `--limits` or `//limits` from configurable limit profiles (`default`, `relaxed`, or your own) and capped by the session host; `delegate_task` subagents that run with at most the parent's tools and approval policy |
| Shell access | Direct `$` commands, sticky `$$` mode, persistent `cd`, command/path completion, pipelines, colors, pagers, and full-screen PTY applications |
| Sessions | Multiple named sessions per user and host; ephemeral, daemon-lifetime, and durable lifecycle modes; common switching for idle prompts, active agent turns, and interactive processes |
| Network fabric | SSH-connected macOS and Linux hosts in the same session catalog; remote creation, switching, execution, completion, viewing, detach, and manual reconnect |
| Detachment | Daemon-owned agent turns and interactive processes continue after controller disconnect; bounded event and terminal-output replay on return |
| Headless runs | `xshell run` runs one agent turn for a script: text or versioned JSON Lines output, documented exit codes, cancellation on SIGINT/SIGTERM, detached jobs followed by session or by `--turn TURN_ID` with `wait`/`status`/`result`/`cancel`, turn outcomes that survive a daemon restart, per-turn usage and an audit-log reference in the result, image attachments (`--attach`), and approvals decided by a policy file or an approval channel ([headless runs](docs/headless.md)) |
| Models | Named profiles, live `//model` switching, per-session bindings, per-model history budgets, and environment-based credentials that are never printed or sent over the session protocol; vision models (`vision = true`) take images attached with `//attach` or `xshell run --attach`, and can look at image files themselves with the `view_image` tool |
| Viewing | Streamed terminal Markdown, tables, a safe reStructuredText subset, policy-driven pagination, local rendering of text acquired from either local or remote sessions with `//view`, and images opened in a local image viewer |
| Safety | Exact-command approval, a per-call approval policy (always allowed, allowed, denied) that clients can only tighten, blocked paths agent tools can never read, remote-host approval ceilings, cwd-confined file tools, sensitive-path gating, execution time/output limits, process-group cleanup, a filtered environment for agent shell commands, a control token on daemon connections, and daemon-wide limits on sessions and concurrent turns |
| Embedding | `xshelld` is also a library: another program can build the same daemon with its own compiled-in tools and per-turn system-prompt context, and limit each session to chosen tools ([tool providers](docs/tool-providers.md)) |
| Audit | Separate append-only service, hash-chained JSONL, Ed25519-signed checkpoints, daemon-side execution events, and opt-in bounded byte-for-byte PTY stream capture |

`//connect` can start or restart an already-installed remote daemon for you,
with explicit authorization and a re-probe before it connects. The major pieces
that are **not** implemented yet are automatic *installation* and upgrade of
`xshelld` on remote hosts, resilient SSH supervision, a shared `/xshell`
filesystem namespace, inline terminal graphics, viewer plugins beyond text and
images, CAD rendering, multi-user
sessions and ACLs, and restoration of an in-flight process across an `xshelld`
restart. Durable per-directory handoff notes and persistent goals
(`XSHELL.md`, `//goal`) are a [design proposal](docs/xshell-md-continuity.md),
not yet implemented. FutureShell—the contractual workflow and bounded-rollback language
planned on top of this fabric—is currently a design and roadmap, not an
executable language.

An experimental typed dataflow representation for FutureShell is available in
`crates/xshell-flow`. It models tasks, contract-gated branches, parallel joins,
and bounded feedback loops. See [the Flow IR prototype](docs/futureshell-flow-ir.md).
The `xshell-plan` crate lowers valid flows into deterministic Plan V0 task
templates and can resolve provisional program and predicate catalogs into
pinned plan identities; see [the Plan V0 prototype](docs/futureshell-plan-v0.md).
Current milestone state, blockers, and artifact traceability are maintained in
[FutureShell status](docs/futureshell-status.md). The accepted FS0 semantics
baseline is indexed by the [FS0 specification package](docs/futureshell-fs0.md)
and its [review record](docs/futureshell-fs0-review.md).

## Build and run

xshell targets macOS and Linux and requires Rust 1.95 or newer.

### Before the first build: install Rust

Skip this if `cargo --version` already prints 1.95 or newer.

On macOS, install Apple's command-line tools (the compiler and linker), then
Rust:

```sh
xcode-select --install
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

On Ubuntu or Debian:

```sh
sudo apt update && sudo apt install -y build-essential curl git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Accept the default install, then open a new terminal so `cargo` is on your
`PATH`. The repository's `rust-toolchain.toml` picks the right toolchain on the
first build.

### Install

```sh
git clone https://github.com/rdevaul/xshell.git
cd xshell
./scripts/install.sh
```

The script builds xshell and its session service, installs them to
`~/.cargo/bin/xshell` and `~/.cargo/bin/xshelld`, and ends with
a line confirming the install. If `~/.cargo/bin` is not on your `PATH` yet, it
prints the line to add to your shell's start-up file.

Then run `xshell`. The first time, it opens a welcome screen that finds your
model server and saves a profile for you, then asks two questions (auto
mode, sessions) and starts `xshelld` if you want sessions (see
[the welcome screen](docs/welcome-screen.md)); `xshell setup` opens it again
later. How xshell looks is set out in the
[design guidelines](docs/design-guidelines.md). To run from the checkout without installing:

```sh
cargo run -p xshell-cli
```

For persistent home-lab services, enable the session fabric in your config and
use `./scripts/runall.sh --config /absolute/path/to/config.toml`. The
[home-lab runner guide](docs/runall.md) covers service ownership, readiness,
explicit restarts, and logs. The runner also requires Python 3.11 or newer.

The standalone mode keeps execution inside the CLI and is the shortest path to
trying the agent/shell REPL. The three input routes are always explicit:

```text
Explain the architecture of this repository   # send to the active agent
$git status --short                            # run in the ordinary shell
$$rg "TODO" crates                             # enter sticky shell mode
//status                                       # invoke the xshell control plane
```

In sticky shell mode, following prompts begin with an editable `$`. Backspace
over it and submit plain text to return to agent input.

The default tool approval mode is `ask`. Other modes are intentional command
line choices:

```sh
cargo run -p xshell-cli -- --approval ask  # prompt before agent shell tools
cargo run -p xshell-cli -- --approval off  # deny agent shell tools
cargo run -p xshell-cli -- --approval auto # unattended; trusted workspaces only
```

## Models and providers

The welcome screen is the quickest way to add a model: type the server's
address (`localhost`, a LAN or Tailscale address, or a URL), choose the model,
and press ⏎. It reads the model's context window, reply limit and capabilities
from the server and saves a profile with comments saying where each value came
from ([model discovery](docs/model-discovery.md)).

To write profiles by hand, copy the example configuration and edit them:

```sh
mkdir -p ~/.config/xshell
cp config.example.toml ~/.config/xshell/config.toml
```

The example contains Ollama, OpenRouter, and generic OpenAI-compatible
profiles. Credentials remain in environment variables; `api_key_env` contains
the variable's **name**, never its value:

```toml
default_model = "openrouter-qwen"

[models.openrouter-qwen]
provider = "openai"
model = "YOUR_OPENROUTER_MODEL"
base_url = "https://openrouter.ai/api/v1"
api_key_env = "OPENROUTER_API_KEY"
max_history_bytes = 131072
```

```sh
export OPENROUTER_API_KEY='your-key-here'
cargo run -p xshell-cli -- --profile openrouter-qwen
```

OpenAI's own models use the same `provider = "openai"`. For a reasoning
model, set `api = "responses"`: xshell then speaks the Responses API, which
returns the model's reasoning so that it can be sent back with the next tool
step, where Chat Completions discards it between steps. The reasoning arrives
encrypted, is kept with the session, and nothing is stored at OpenAI. `effort`
sets how much the model reasons, on either API (see
[docs/openai-provider.md](docs/openai-provider.md)).

```toml
[models.gpt]
provider = "openai"
api = "responses"
model = "YOUR_OPENAI_REASONING_MODEL"
api_key_env = "OPENAI_API_KEY"
effort = "medium"
max_output_tokens = 32768
```

Anthropic models use `provider = "anthropic"`, which speaks the Messages API
directly (see [docs/anthropic-provider.md](docs/anthropic-provider.md)). Set
`effort` explicitly, since its default differs by model. Thinking stays off
unless `thinking = "adaptive"`; its signed blocks are kept with the session
and sent back unchanged, as the API requires during tool use. Prompts are
cached for five minutes by default (`cache_ttl = "1h"`, `"auto"` or `"off"` to
change it; `"auto"` moves to one hour once a tool in the turn has run for four
minutes); a run's `usage.tokens` shows the cache reads. For long runs,
`context_management = "compact"` has the API summarize the conversation once the
prompt reaches `compact_at_tokens` (150000 by default). xshell's own compaction is
off for an Anthropic profile, because editing messages already sent invalidates the
model's signed reasoning: without `context_management = "compact"` the history
grows until the context window is full, and the turn that overflows it fails.
`history = "editable"` turns xshell's own compaction back on.

```toml
[models.opus]
provider = "anthropic"
model = "claude-opus-5-5"
api_key_env = "ANTHROPIC_API_KEY"   # sent as x-api-key; auth = "bearer" for gateways
effort = "high"
max_output_tokens = 64000
```

A gateway that issues short-lived tokens needs `api_key_command` instead of
`api_key_env`: a program, with its arguments, whose standard output is the
credential.

```toml
[models.gateway]
provider = "anthropic"
model = "claude-opus-5-5"
base_url = "https://gateway.example.net/anthropic"
auth = "bearer"
api_key_command = ["/usr/local/bin/gateway-token", "--audience", "models"]
api_key_command_env = ["GATEWAY_BOOTSTRAP"]   # variables the command also receives
api_key_ttl = "5m"                            # the default
```

- xshell runs the command without a shell, with a small fixed environment
  (PATH, HOME and the like) plus the variables `api_key_command_env` names.
  It allows 30 seconds and 16 KiB of output.
- The credential is kept in memory for `api_key_ttl`, then the command runs
  again. It also runs again, once, when the endpoint answers 401.
- Each run that produces a new credential is a `credential_refreshed` audit
  record, which names the profile and never the credential.
- In a daemon-backed session the command is `xshelld`'s own: a client can only
  name the profile, and `xshelld` runs the command its own configuration gives
  that profile, for that profile's provider and `base_url` only.

Within xshell, `//model` (also `//models`) lists the configured profiles to
choose from, with *+ add a model* above them, and `//model NAME` switches the
active session to a fresh conversation. Both work while a turn runs, for the
next one. Clearing history on a
model switch prevents context supplied to one provider from silently crossing
into another. In daemon-backed sessions, the credential variable is resolved
in the `xshelld` environment on the machine doing the work, and that daemon
sends a credential only where its **own** configuration says to: a profile
that names `api_key_env` must also exist, with the same `provider`,
`base_url`, and `api_key_env`, in the configuration `xshelld` loads on that
machine (by default the same `~/.config/xshell/config.toml`). A remote host
needs such a profile in its own configuration. Models without a key, such as
a local Ollama, need none. Keys are sent only over `https`, or plain `http`
to a loopback address, and provider redirects are not followed.

## Persistent local sessions

Enable the fabric and start the per-user session daemon:

```toml
[session_fabric]
enabled = true
required = true
host_alias = "rich-laptop" # choose a distinct name for each machine
default_session = "default"
max_approval = "ask"
pty_escape = "ctrl-]"
```

```sh
cargo run -p xshell-session --bin xshelld -- \
  --config ~/.config/xshell/config.toml

# In another terminal:
cargo run -p xshell-cli -- --session default
```

To keep the daemon running without a terminal, install it as a per-user service
— a `launchd` agent on macOS, a `systemd --user` unit on Linux:

```sh
xshelld service install     # write the unit, start it, report readiness
xshelld service status      # unit state plus whether the daemon answers
xshelld service stop        # stop it, keeping the unit
xshelld service start       # start an installed service
xshelld service restart     # replace the daemon, draining its work first
xshelld service uninstall
```

The unit runs the installing binary and pins the configuration file it
resolved, since a service does not inherit `XSHELL_CONFIG` from your shell;
reinstall after moving either. Nothing is installed system-wide or as root. On
Linux, `loginctl enable-linger` is required for the service to outlive your
login session; on macOS a launch agent runs only while the user is logged in.
See [session fabric](docs/session-fabric.md#per-user-service-management).

Give each host a distinct `host_alias` and restart its daemon after changing
the value. If aliases still collide, xshell adds a short stable host-ID suffix
in catalogs, completion, and the session picker so every target remains
distinguishable and selectable.

Useful session commands include:

```text
//sessions                            # catalog sessions on every connected host
//history                             # list input entered in this client
//new bees --durable                  # durable conversation and cwd
//new ornithopter --model local-qwen  # create with a selected model
//name wasps                          # rename the current session (protocol 44)
//switch bees                         # switch by local session name
//switch local:default                # explicitly select this host
//resume                              # return to this session's active work
//stop                                # stop its agent turn or interactive process
//detach                              # leave a persistent session running and exit
//close                               # delete it and fall back to the previous session
//quit                                # detach and exit without deleting the session
```

Lifecycle modes differ deliberately:

| Mode | After controller detach | After daemon restart |
|---|---|---|
| `ephemeral` | deleted | deleted |
| `daemon` | retained | deleted |
| `durable` | retained | conversation, model, and cwd restored |

Active agent turns and interactive processes survive controller disconnect but
not daemon restart. Durable session snapshots are written atomically and are
restored detached. A finished agent turn's outcome is kept as a record in the
daemon's state directory (except for `ephemeral` sessions) and can still be
read with `xshell result --turn` after a restart.

## One fabric across hosts

Install the same xshell build on a remote macOS or Linux host, make `xshelld`
available on its non-interactive SSH `PATH`, and start its per-user daemon.
From the same xshell checkout and revision used by the controller:

```sh
cargo install --locked --path crates/xshell-session
xshelld --config ~/.config/xshell/config.toml
```

The second command runs the daemon in the foreground, which is convenient for
initial testing; leave that terminal open. Ensure `$HOME/.cargo/bin` is on the
remote account's non-interactive SSH `PATH`. For zsh, put the following in
`~/.zshenv` (not only `~/.zshrc`):

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

Verify discovery from the controlling host before connecting:

```sh
ssh rich@mini.local 'xshelld probe'
```

The probe emits one JSON object. It reports the installed binary and supported
protocol versions plus a daemon status of `ready`, `incompatible`, `rejected`,
or `unavailable`; it does not start a daemon or alter any session.

Then connect using the SSH identity and policy you already use:

```text
//connect rich@mini.local
//connect rich@mini.local --session cad
//sessions
//switch mini:cad
//switch local:bees
```

xshell invokes `ssh -T` and `xshelld serve-stdio`; it opens no inbound service
and does not replace OpenSSH authentication, host-key verification,
`~/.ssh/config`, or agent handling. Each remote daemon enforces its own model
credentials, sensitive-path policy, and maximum approval level. Only sessions
marked `fabric` are exported; `host_only` sessions remain private to that host.

Remote command and path completion is evaluated by the remote daemon against
its inherited `PATH` and the session cwd without sourcing shell startup files,
aliases, functions, or native completion frameworks.

Automatic remote installation and upgrade of `xshelld`, reconnection
supervision, and SSH connection multiplexing remain planned work. See the
[session-fabric design](docs/session-fabric.md).

## Full terminal applications without a second abstraction

A directly entered `$` command in a fabric-backed interactive session runs as
that session's interactive process. It receives a real PTY, so commands such as
these behave normally:

```text
$cat data.json | jq | less
$htop
$emacs -nw design-notes.md
```

The process belongs to the session; it is not a separately managed user-facing
object. The default `Ctrl-]` router is also available at the xshell prompt and
while an agent turn is streaming or waiting for approval, so long-running work
never traps the controller in one session. In a PTY, its control bytes are not
sent to the process:

| Sequence | Action |
|---|---|
| `Ctrl-] s` | Open the unified session picker; `n` creates a session on the current host |
| `Ctrl-] d` | Detach to the xshell session prompt |
| `Ctrl-] l` | Return to the previously focused session |
| `Ctrl-] n` / `Ctrl-] p` | Cycle sessions |
| `Ctrl-] q` | Stop the current agent turn or interactive process |
| `Ctrl-] ?` | Show key help |
| `Ctrl-] Ctrl-]` | Send a literal prefix byte to a focused PTY |

The prefix is configurable via `pty_escape`. It is consumed before the line
editor and before the focused program, so choosing a key such as `ctrl-m` or
`ctrl-i` takes Enter or Tab over throughout xshell. Those choices stay
available — xshell warns at startup instead of rejecting them — and doubling the
prefix still sends the literal byte. See [PTY sessions](docs/pty.md#choosing-a-prefix).

Switching releases focus without cancelling work or answering a pending
approval; returning to the session replays and resumes it. Daemon and durable
sessions retain the process across stream or controller disconnects and keep up
to 1 MiB of output for replay. xshell forwards terminal bytes and resize events
rather than emulating a terminal, preserving curses and Emacs behavior. See the
[PTY design and trust boundary](docs/pty.md).

## Rendering and `//view`

Agent Markdown is rendered incrementally as headings, paragraphs, lists,
quotes, links, tables, inline code, and fenced blocks. Prose wraps to terminal
width while source conversation and audit records retain the model's original
text. Model output is stripped of terminal control sequences before display;
`NO_COLOR` is honored.

```toml
[rendering]
markdown = "auto" # auto, always, never
color = "auto"    # auto, always, never
# width = 100
```

The modular viewer uses the same renderer for files:

```text
//view README.md
//view docs/design.rst
//view --as markdown notes.txt
//view --paginate long-report.md
//view --no-paginate short-notes.md
```

The active session host acquires the source and the controller renders it
locally, so `//view` behaves consistently across SSH without opening a viewer
port. Markdown and a safe reStructuredText subset are built in. Text
acquisition is bounded to regular UTF-8 files of at most 4 MiB and records
content metadata in the audit trail. Long views are paged automatically on interactive terminals;
short or redirected output remains inline. Pagination can be configured by
presentation class or viewer and overridden for one command. The configured
pager is an argument vector executed directly rather than a shell command;
xshell's default is `less -R -X` in secure mode.

```toml
[view]
pagination = "auto" # auto, always, never
pager = ["less", "-R", "-X"]

[view.classes.text]
pagination = "auto"

[view.viewers.markdown]
pagination = "always"
```

`//view` on a PNG, JPEG, GIF or WebP file (at most 20 MiB) opens it in this
machine's image viewer: `open` on macOS, `xdg-open` elsewhere, or the command
in `view.image_viewer`. When the session is on another host, the file is
copied to a private temporary directory first.

```text
//view renders/bracket.png
//attach renders/bracket.png        # send it to a vision model with your next message
//attach --local ~/Desktop/photo.jpg  # a file on this machine, not the session host
```

With a model profile marked `vision = true`, `//attach` adds an image to your
next message, and the agent can look at image files in its working directory
with the `view_image` tool. Images are scaled to at most 1568 px and
re-encoded by the session host before a model sees them. See
[session fabric](docs/session-fabric.md#history-compaction).

Inline terminal graphics, viewers for other binary or media types, viewer
plugins, and F3D integration are next-stage work. See the
[viewer architecture](docs/viewers.md).

## Safety and auditability

xshell is agentic infrastructure, not a sandbox. Its controls make authority
visible and bounded:

- `read_file`, `list_directory` and `view_image` are confined to the session cwd: the path
  is walked one component at a time without following symlinks implicitly,
  and the read uses the object that walk opened, so it cannot be swapped
  between the approval decision and the read. Reads and listings are bounded
  before memory is allocated.
- `write_file` and `edit_file` are confined the same way: the deepest
  existing directory is opened by that walk, missing directories are created
  only after approval, and a symlink at the file itself is refused, never
  written through. A write lands all at once, through a temporary file and a
  rename. Every write is gated like a shell command (run in `auto`, prompted in
  `ask`, refused in `off`), and the prompt shows the canonical path and a
  preview. A write to a sensitive path, or to a shell start-up file, git hook
  or the like, prompts even in `auto`, so a headless run refuses it;
  `--approve-sensitive-writes` (`--approval auto-sensitive`) runs it, where the
  daemon's `max_approval` allows. See [agent tools](docs/agent-tools.md).
- Long commands run as background jobs (`run_shell` with `background: true`):
  xshell holds each job's process group, `job_output` reads or waits for it
  and `job_kill` stops it, and every job, and any process a foreground command
  left running, is killed when the turn ends.
- Credential-like paths such as `.env`, `.ssh/**`, private keys,
  `.git/config`, and Terraform state are approval-gated by default, judged
  from the file's full path so the answer is the same from any cwd.
- Agent shell tools display an escaped, byte-faithful command before approval;
  `y` then Enter runs it, `n` (or Enter alone) denies it and continues the
  turn, and `q` aborts the turn. Keys typed before the prompt appeared are
  discarded, so typeahead cannot approve a command.
- Agent shell commands run in a non-login shell with a filtered environment
  (PATH, HOME, locale and terminal variables only; provider keys and other
  variables the daemon holds are not passed), 64 KiB of captured output per
  stream, a per-command timeout from the turn's limit profile (60 seconds by
  default), and a separate process group that is killed as a unit; on
  cancellation or timeout the group is killed again, a bounded number of
  times, until it is empty, to catch a process forked during the first kill.
- Shell deny rules (`denied = ["run_shell: rm *"]`) are matched against the
  programs a command would actually run, not its text. A command the policy
  cannot fully read is prompted in `ask` mode and denied otherwise. A deny
  list cannot see what an allowed program does internally.
- Connections to `xshelld` must present a control token the daemon writes
  beside its socket at each start, and the daemon refuses connections from
  processes it started itself, so an agent's commands cannot answer their own
  approvals. One consequence: run `xshell` from a terminal outside xshell,
  not from a `$` command or a program started inside it.
- xshell's own state directory, audit directory, configuration file and
  control token are always blocked from agent file tools, reads and writes.
- A daemon accepts at most `session_fabric.max_sessions` sessions (256 by
  default) and runs at most `max_concurrent_turns` turns at once (8 by
  default); beyond either, requests are refused.
- A `delegate_task` subagent runs inside its parent's turn with at most the
  parent's tools (read-only by default, never `delegate_task`), the parent's
  approval policy, and the same turn budget. Its shell requests are approved
  by whoever is attached to the parent, tagged with the subagent's name.
- A remote daemon's `max_approval` ceiling can make a controller's requested
  policy stricter, never more permissive.

For tamper-evident records, `xshell-auditd` writes append-only, hash-chained
JSONL with periodic and final Ed25519-signed checkpoints. `xshelld` records at
the execution boundary, including detached agent work. Interactive-process
lifecycle is recorded at the daemon when auditing is enabled; byte-for-byte
input and output capture is an explicit, bounded opt-in because it can include
passwords and other sensitive terminal data.

```toml
[audit]
enabled = true
required = true
socket = "/ABSOLUTE/PRIVATE/PATH/audit.sock"
directory = "/ABSOLUTE/PRIVATE/PATH/audit"
terminal_stream = false
terminal_stream_max_bytes = 16777216
```

A same-user development deployment protects logs from accidental modification,
not from commands running with that user identity. Tamper resistance requires
running the audit service as a dedicated OS account with a protected directory.
Federated or public timestamp witnessing is designed for later addition. See
the [audit design, deployment guidance, and verifier](docs/auditing.md).

## Direction

The [dual-mandate development roadmap](docs/xshell-development-roadmap.md) is the
current cross-product sequencing plan: repair shared correctness, establish a
common authorization boundary, and advance daily-driver usability alongside a
narrow controlled deployment. A small local workflow will prove execution,
evidence, selective promotion, and recovery before broader runtime expansion.

The implemented session fabric is the substrate for the broader xshell vision:
transparent cross-host resources, agentic CAD workflows around
[yapCAD](https://github.com/rdevaul/yapCAD), richer viewer plugins, and
FutureShell programs with explicit agent selection, resource budgets,
deterministic contractual evidence, selective state promotion, and bounded
rollback guarantees.

- [Current system specification](xshell-specification.md)
- [Design, security, and usability review](docs/xshell-design-security-usability-review.md)
- [Dual-mandate development roadmap](docs/xshell-development-roadmap.md)
- [Security finding ledger](docs/xshell-security-findings.md)
- [Execution mode conformance](docs/xshell-mode-conformance.md)
- [Session fabric: daemon, protocol, policies, and transports](docs/session-fabric.md)
- [Headless runs](docs/headless.md)
- [PTY sessions](docs/pty.md)
- [Viewers](docs/viewers.md)
- [Auditing](docs/auditing.md)
- [Subagents: design and staged plan](docs/subagents-design.md)
- [Tool providers, per-session tool selections, turn context, and the embeddable daemon](docs/tool-providers.md)
- [MCP bridge (design)](docs/mcp-bridge.md)
- [Contained shell commands (design)](docs/shell-sandbox.md)
- [Per-user executors (design)](docs/fabric-executor-design.md)
- [Signed skills (design)](docs/signed-skills.md)
- [Agentic CAD plan](docs/agentic-cad-plan.md)
- [XSHELL.md durable handoff and goals (proposal)](docs/xshell-md-continuity.md)
- [Home-lab service runner](docs/runall.md)
- [Original implementation plan and detailed backlog](xshell-implementation-plan.md)
- [Release artifacts and signing](docs/releasing.md)
- [FutureShell status and traceability](docs/futureshell-status.md)
- [FutureShell FS0 specification package](docs/futureshell-fs0.md)
- [FutureShell roadmap](docs/futureshell-roadmap.md)
- [FutureShell implementation plan](docs/futureshell-implementation-plan.md)

xshell is under active development. Review agent tool requests, keep recoverable
copies of important data, and do not assume unimplemented isolation guarantees.

Licensed under the [MIT License](LICENSE).
