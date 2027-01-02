# xshell session fabric

This document describes the session fabric: `xshelld`, its protocol, its
policies and its transports. The
wire types in `xshell-session` are authoritative; incompatible changes require
a protocol-version increment.

## Current boundary

`xshelld` is a per-host, per-OS-user execution and state service. It owns
session identity, attachment arbitration, model adapters, agent/tool loops,
approval rendezvous, shell execution, conversation snapshots, and durable
serialization. The attached `xshell` CLI is a controller and renderer. The
standalone CLI retains an in-process execution path when the fabric is
disabled.

The client and daemon exchange newline-delimited JSON over a Unix-domain
socket or an authenticated SSH stdio proxy. The first request must be `open`
with the protocol versions the client speaks and, for anything beyond a probe, the daemon's
control token (see [Who may control the daemon](#who-may-control-the-daemon)).
The daemon
returns a connection-scoped client UUID and its stable host ID, host alias, and
OS user. Requests and responses are bounded at 64 MiB.
Set `session_fabric.host_alias` to a short, distinct name for each machine; if
it is omitted, `xshelld` advertises the operating-system hostname. The
`--host-alias` daemon argument overrides the configured value. If two connected
daemons nevertheless advertise the same alias, the controller appends the
shortest distinguishing host-ID prefix (for example `Mac.lan#12ab34cd`) in
session listings, completion, selectors, and the interactive picker.
**Protocol versions are negotiated.** Each build speaks a range of versions,
`MIN_SESSION_PROTOCOL_VERSION` to `SESSION_PROTOCOL_VERSION`
(`crates/xshell-session/src/model.rs`), currently 36 to 39.

- **The handshake:** `open` carries the client's newest version
  (`protocol_version`) and its oldest (`min_protocol_version`). The daemon
  answers with the newest version both speak, and refuses with
  `protocol_version` when the ranges do not meet. A client that sends no
  minimum speaks only the one version, as every client before 37 did.
- **An older client on a newer daemon:** the daemon leaves out events the
  agreed version does not have. Sequence numbers keep their gaps.
- **A newer client on an older daemon:** the client refuses to send a request
  the agreed version does not have, and says which host must be upgraded.
- **Remote hosts:** `xshelld probe` reports the range of the installed binary.
  The controller connects when the range meets its own, so one host can be
  upgraded at a time.
- **Upgrade order:** daemons first. A daemon serves clients back to its
  minimum, and a daemon from before version 37 refuses every other version.
- **Each PTY stream** is its own connection and agrees on a version the same
  way.

When the protocol changes, bump `SESSION_PROTOCOL_VERSION` and decide whether
the minimum can stay:

- **It can stay** when the change is a new event or a new request. Give it its
  version in `SessionEventKind::since_protocol` or
  `ClientRequest::since_protocol`; neither compiles until a new variant is
  listed. A new optional field that an older peer may safely ignore needs
  nothing.
- **Raise the minimum to the new version** when an older peer would fail or
  be wrong:
  - a new value in a field both versions send, such as a new approval policy,
    which an older peer cannot read;
  - a field an older daemon would ignore when ignoring it is unsafe, such as a
    limit or a credential route, unless `since_protocol` checks for it;
  - an event a client must see to behave correctly, such as one it answers;
  - a change in what an existing message means.

Raising the minimum is what a version bump meant before 37: both sides are
upgraded together. The audit protocol (`xshell-auditd`) is still matched
exactly.

Changes by version, newest first:

- v41 adds `outcome` on the `tool_result` execution event: `ok`, `error`,
  `refused`, `cancelled`, `timed_out` or `unknown` (see
  [headless events](headless.md)). The minimum stays at 40: an older client
  ignores the field, and an event from an older daemon has none.
- v40 adds `approval_key` on the accepted response and on `approve` (see
  [Who may control the daemon](#who-may-control-the-daemon)). The minimum
  rises to 40.
- v39 adds `subagents` on the model binding (see
  [Subagent models](#subagent-models)), `model` on the `subagent_started`
  event, and `last_prompt` on a turn's token usage. The minimum stays at 36:
  the client refuses to send a binding with subagent models to an older
  daemon, which would drop them and run subagents on the session's model.
- v38 adds the `provider_retry` event and `provider_retries` on the turn
  limits. The minimum stays at 36: an older client is not sent the event.
- v37 adds `min_protocol_version` on `open`, and
  `min_supported_protocol_version` on the probe report.
- v36 adds `tokens` on the turn limits, `limit` on a turn's token usage, and
  the `auto` value of `cache_ttl`.
- v29 to v35 are described beside `SESSION_PROTOCOL_VERSION` in the source.

- v28 adds `shell`, a session's shell containment, on session creation and
  the session descriptor ([contained shell commands](shell-sandbox.md)).
- v27 adds `attach_image` and `view_image`, which read an image file on the
  session host.
- v26 adds the control `token` on `open` and refuses requests on a
  connection that did not present it.
- v25 adds `upload_image`, images on an agent turn's input, the `view_image`
  agent tool, and images on tool results.
- v24 adds `locate_turn` and durable turn records.
- v23 adds `vision` on the model binding.
- v22 adds `tools`, a session's tool selection, on session creation and the
  session descriptor.
- v21 adds the `turn_summary` event (usage and audit reference).
- v20 adds the `tool_declared` approval reason, for provided tools that
  require approval.
- v19 adds `tool_output_bytes` to the turn limits.
- v18 adds the `blocked_path` decision basis.
- v17 adds `source` on approval replies, and `basis` and `approval` on
  `tool_decision`.

Protocol v14 adds the `delegate_task` subagent events
(`subagent_started`, `subagent`, `subagent_finished`; see
[subagents](#subagents)). Protocol v13 adds the `auto_continued` event and the
`reasoning` and `finish_reason` fields on agent responses. Protocol v12 adds an
explicit stopping phase, so a controller does not report a cancellation as
complete while owned process cleanup is still in progress. Protocol v11 makes
session activity self-describing: the session
catalog distinguishes idle prompts, agent turns, and interactive processes,
including the process command and stream attachment state. Protocol v10 added
the `history_compacted` execution event. Protocol
v9 added the `tool_skipped` event, emitted for each tool call that was never
evaluated because the user aborted the turn at an earlier call in the same
response.

## Approval policy ceiling

The daemon executes agent tools, so the daemon owns the upper bound on how
much unattended execution it permits. `session_fabric.max_approval` (default
`ask`) is the most permissive policy applied to any turn. The levels, least
permissive first, are `off`, `ask`, `auto` and `auto_sensitive`, which is
`auto` with writes to sensitive paths run too (see
[agent tools](agent-tools.md)). A client requesting
a more permissive policy is clamped and informed through the `turn_started`
event's `requested_approval` field; the CLI prints a one-line notice. This
matters once a controller on one host submits turns to `xshelld` on another:
the remote operator's configuration, not the controller's flag, decides
whether shell tools may run without a prompt there.

## Approval policy

`[session_fabric.approval_policy]` decides, call by call, which agent tool
calls run, which need a human decision, and which are refused. It has four
optional lists:

```toml
[session_fabric.approval_policy]
always_allowed = ["read_file", "list_directory", "run_shell: yapcad export *"]
allowed        = ["run_shell: yapcad *", "run_shell: f3d *", "run_shell: git status"]
denied         = ["run_shell: rm *", "run_shell: git push --force *"]
always_ask     = ["run_shell: git push *", "run_shell: sudo *"]
```

An entry names a tool, `run_shell` with a pattern matched word for word
against the command's parsed arguments (`*` matches within a word, and a final
`*` matches any remaining words), or a file tool (`read_file`,
`list_directory`, `view_image`, `write_file`, `edit_file`) with a path pattern (matched as sensitive paths are, except that only `denied`
entries ignore letter case; write allow patterns in the case stored on disk). Each call is decided by the
first rule that matches:

| The call | `off` | `ask` | `auto` |
|---|---|---|---|
| matches `denied` | deny | deny | deny |
| matches no list while an `allowed` list exists | deny | deny | deny |
| matches `always_ask` | deny | prompt | prompt |
| matches `always_allowed` | deny | run | run |
| matches `allowed` | deny | prompt | run |
| is unlisted, with no `allowed` list | default | default | default |

- **Default:** the behaviour without a policy. Read-only calls on
  non-sensitive paths run; shell commands and sensitive reads are denied,
  prompted, or run by mode. In `off`, a call that can change anything is
  always denied, including a read-write tool from a
  [tool provider](tool-providers.md) that needs no approval.
- **Denied wins:** a `denied` entry overrides an `always_allowed` or `allowed`
  entry it covers, and xshelld reports each override when it starts.
- **Always ask:** a call matching an `always_ask` entry is put to a person in
  every mode that can ask, `auto` and `auto-sensitive` included, whatever an
  allow entry says. It is how `auto` keeps a person in the loop for the
  commands that matter: pushes, deployments, privilege escalation. With
  nobody to answer, as in a headless run without an approval channel, the
  call is denied. Entries are matched as `denied` entries are, against every
  program a command would run, so `/bin/rm`, `command rm` and `true && rm`
  all match `run_shell: rm *`; and a command that cannot be read reliably
  enough to know it does not match is asked about too. These are patterns,
  not an understanding of what a command does: `python deploy.py` matches no
  entry for the programs that script runs. A client's own policy may add
  `always_ask` entries, since asking is a restriction. The list is part of
  session protocol 45: a client does not send one to an older daemon, and
  an older client is shown the prompt without the entry that caused it.
- **Allow patterns** match one simple command as written: no pipeline, `;`,
  `&&`, redirection, substitution or brace expansion, and a plain command
  word compared literally (`./make` and `FOO=1 make` are not `make`). `*`
  inside a pattern word does not match `/`; a pattern word that is exactly
  `*` matches one word, and a final `*` any remaining words. An allow never
  matches when an argument has a `..` component or an unquoted glob or
  tilde, so `run_shell: cat docs/*` does not allow
  `cat docs/../../etc/passwd`, and `run_shell: rm -rf build/*` does not
  allow `rm -rf build/../..`. Only a bare `run_shell` entry matches compound
  commands. A pattern word with a directory before its `*` (`docs/*`) is a
  grant for that directory: the argument is resolved through symbolic links
  when the call is decided, and the pattern does not match when it leads
  outside the directory. An allow pattern allows whatever the program it
  names can do with the arguments it matches. `python *` and `./build.sh`
  allow whatever that code does, and `git *`, `find *` or `make *` allow the
  options of those programs that run other commands.
- **Deny patterns** are checked against every program a command would run
  (F19). The command is split with the shell's quoting rules, so a quoted
  `;` is text and a redirection target is not a command. Each command word
  is resolved as the shell would resolve it: a path against the session's
  working directory, a bare name through `PATH`, then through symlinks. It
  matches a denied program by name, letter case ignored, or by being the
  same file (a hard link). `command`, `exec`, `nohup`, `time -p` and `env`
  with only assignments, `-i` or `-u` are seen through. So
  `run_shell: rm *` denies `RM -rf x`, `/bin/rm -rf x`, `command rm -rf x`,
  `exec rm -rf x` and `./tidy -rf x` when `tidy` links to `rm`.
- **Fail closed:** when a policy has `run_shell` deny patterns, a command it
  cannot fully check is never run unattended. It is prompted in `ask` mode
  and denied otherwise, with the `uncheckable_command` basis. That covers:
  - substitutions, parameter and brace expansion, here-documents, and
    command words that are not plain (`FOO=1 rm`, `r?`, `=rm`, `~/bin/x`);
  - shell grammar and wrappers that run a program the policy cannot see:
    `sudo`, `xargs`, `coproc`, `repeat`, `eval`, `source`, `.`, `nice`,
    `timeout`, `setsid`, `watch`, `flock`, `chroot`, `script` and similar;
  - other programs that take a command to run: `arch`, `ssh`, `tmux`,
    `screen`, editors (`vim -c`, `emacs --eval`), package runners (`npx`,
    `bunx`, `uvx`), and a program used with a launching subcommand
    (`npm exec`, `pnpm dlx`, `uv run`, `bundle exec`, `docker run`,
    `kubectl exec` and the like);
  - a program a denial names with a fixed argument, run with an option
    where that argument would be. Pattern words are compared by position,
    so under `run_shell: git push *` the command `git -C . push` cannot be
    checked, and neither can `git --version`;
  - every shell (`sh -c '…'`, `echo … | sh`, `busybox`), and interpreters
    given inline code or standard input (`python -c`, `perl -e`, `node -e`,
    `awk` without `-f`, `sed` with its `e` command or `s///e`); an
    interpreter given an existing script file is checked as that program;
  - `find` with `-exec`, `-execdir`, `-ok`, `-okdir` or `-delete`, and `git
    -c` (which can define an alias that runs a shell command);
  - in a compound command, a part that could change what a later part runs:
    an output redirection, or a name-binding or file-writing command
    (`hash`, `alias`, `export`, `ln`, `cp`, `mv`, `curl`, `tee`, `chmod`,
    ...) in any part but the last, and a command word with `/` in any part
    but the first. So `ln -s /bin/rm r && ./r -rf x` and
    `hash x=/bin/rm; x -rf x` never run unattended.
- **What a denial cannot see.** The policy reads the command, not the
  programs it runs: a script, a Makefile, or any allowed program can still
  do internally what a denied program would, so a deny list is a guard
  against the shell, not isolation (H6 in
  [FutureShell status](futureshell-status.md)). The programs treated as
  running other programs are a list of known cases, which cannot be
  complete: a program on no list that starts another program gets past a
  denial. A shell denial guards against mistakes. It does not hold against
  a model that is trying to get around it. Names are resolved with the
  daemon's `PATH` when the call is decided; a shell startup file that
  changes `PATH` or defines aliases or functions is not seen, and a copy
  (not a link) of a denied program made by an earlier call is not
  recognised. Prefer an `allowed` list, which denies everything unlisted,
  when the goal is to keep a command from running.
- **Client policies:** a client may send its own policy with a turn
  (`xshell --approval-policy FILE`). Each policy decides the call and the
  stricter decision wins, so a client can only restrict: its
  `always_allowed` runs a call without a prompt only where the daemon's
  policy would too. A client policy is silent about calls it does not list.
- **Subagents** are decided by the same policy.

## Sensitive-path policy

`session_fabric.sensitive_paths` lists glob patterns for files an agent must
not read or list without a human decision, even though `read_file` and
`list_directory` are otherwise automatic. The daemon prepares each read before
deciding: the path is walked beneath the session cwd without following
symlinks implicitly, and the policy is evaluated against the canonical
absolute path of the object that walk opened. The read then uses that same
open object, so the file cannot be swapped between the decision and the read,
and the answer does not depend on the cwd. Patterns without `/` match a file
name; patterns with `/` match at any depth, so `.git/config` covers nested
repositories and `.aws/**` covers a project kept inside `.aws`; a leading `/`
anchors a pattern to the filesystem root. Matching ignores letter case, so
`.ENV` and `.SSH/ID_ED25519` are classified like `.env` and
`.ssh/id_ed25519` on a case-insensitive volume such as the macOS default
(and on a case-sensitive one, where they are different files, they are
classified the same way to be safe); on macOS the path also carries the names
the filesystem stores. A match is reported through `approval_requested` with
`reason = "sensitive_path"` (shell tools report `"shell_execution"`; an
`allowed` policy entry that prompts reports `"policy"`; a provided tool that
requires approval reports `"tool_declared"`) and then
follows the turn's approval policy exactly like a shell tool. Omitting the key
selects the built-in defaults; an empty list disables the check.

Sensitivity classes extend this. Each `[[session_fabric.sensitivity]]` table
has an `action` and `patterns`:

```toml
[[session_fabric.sensitivity]]
action = "prompt"    # added to sensitive_paths
patterns = ["secrets/**"]

[[session_fabric.sensitivity]]
action = "block"     # refused to the agent's file tools in every mode
patterns = ["*.pem", "*.key", "*.p12", "id_rsa", "id_ed25519"]
```

A `prompt` path stays gated even when the approval policy always allows its
tool, unless the daemon's own policy names the path (`read_file:
config/.env`); a client policy never can. A `block` path is refused to
`read_file`, `list_directory`, `view_image`, `write_file` and `edit_file` in
every mode, whatever either policy says. A write to a `prompt` path is gated as
a sensitive path. Sensitivity governs the agent's file tools; a shell command
that reads or writes such a file is governed by the policy's `run_shell` rules.
`//view` and `//attach` are the user's own commands and are not checked
against either class.

**xshell's own files are always blocked**, whatever the configuration:
- the session state directory, which holds every durable session's history,
  the image store and turn records;
- the audit log directory (`audit.directory`);
- the configuration file in use, and its whole directory when that is
  xshell's own (`~/.config/xshell`);
- the per-user service's log directory (`~/Library/Logs/xshell` on macOS,
  `~/.local/state/xshell` on Linux), whose logs hold session names, working
  directories and client errors;
- any file named `signing-key`, which is what an audit directory calls its
  signing key.

Each is matched at its resolved absolute path and ignoring case, so a session
whose working directory is the home folder cannot read back another
session's conversation, or a secret it was once approved to see, without
approval. The directories and the configuration file are also matched by
what they are, their device and inode, against every directory a file tool
passes through and the file it opens. A second path to the same place is
therefore blocked too: `/System/Volumes/Data/Users/...` on macOS, a bind
mount on Linux, or a hard link to the configuration file.

A standalone `xshell` knows only its own configuration. It does not block
the state of a daemon started with another `--state-directory`, or an audit
directory that only `xshell-auditd --directory` names, apart from the
signing key.

**One daemon per state directory.** `xshelld` locks its state directory at
startup and refuses to replace a socket another daemon is still serving, so a
second daemon cannot take over the first or overwrite its state. It also
holds a lock beside its socket (`<socket>.lock`) for as long as it runs, so
two daemons with different state directories cannot both claim one socket.

**A working directory that has gone.** A durable session whose working
directory is unavailable (a deleted project, a volume that is not mounted
yet) does not keep the daemon from starting, and is not moved anywhere else:
moving it to the home directory would widen what its agent can read.

- **What is refused:** agent turns, until the directory is back or the
  session is given another one.
- **What still works:** shell commands, so `cd` to a directory that exists
  recovers the session. When a missing volume returns, nothing needs doing.
- **During a turn:** if the directory is removed while a turn runs, the
  turn's history is still saved.

## Who may control the daemon

The socket only admits the user who owns the daemon. That alone would let
anything running as that user drive it, including the commands the daemon
itself runs. An agent's `run_shell` command could then attach a detached
session and approve its own next call, submit a `$` command no approval
policy covers, or change a session's model or history. So `xshelld` also
checks two things on every connection:

- **A control token.** Each start writes a fresh random token beside the
  socket, as `<socket>.token` (`xshelld.sock.token` in the state directory by
  default), readable only by the user. Clients read it from there and present
  it when they open a connection. Without it a connection learns only the
  daemon's identity and protocol version, as `xshelld probe` needs; every
  other request is refused (`unauthorized`), and a wrong token is refused
  outright. Agent read tools can never read the token file: it is in the
  state directory, which is always blocked, and its own path is blocked too.
- **Not one of its own processes.** A connection from a process the daemon
  started, or any of their descendants, is refused whatever it presents
  (`forbidden_descendant`). The token alone would not stop them: the token
  file is readable by every child, and running `xshell` reads it for them,
  so refusing descendants is what keeps an agent command from running
  `xshell` or reading the token with `cat` and connecting. The daemon walks
  the connecting process's parents to its own pid or to pid 1. On Linux the
  daemon is its descendants' subreaper, so a process that double-forks to
  leave the tree is re-parented to the daemon and is still refused; the
  daemon reaps the orphans it adopts. The walk fails closed for a process
  that has gone, so a descendant cannot hand its connection to a child and
  exit before the check. A process that exists but cannot be read (on Linux,
  only under a `hidepid` mount of `/proc`) counts as outside the tree.

Approving a call takes a third thing, which holds however a process
reached the daemon:

- **The turn's approval key.** When a client submits a turn, the daemon
  answers with a fresh random key for that turn and keeps only its SHA-256
  hash. An `approve` request that approves a call must carry the key;
  without it, or with a wrong one, the request is refused
  (`approval_unauthorized`) and the call goes on waiting. The key is never
  written to a file by the daemon or the interactive client: it lives in
  the memory of the client that submitted the turn. A process that attaches
  the session later, whatever it is, does not have it.

  A reply that denies the call or ends the turn needs no key, since any
  attached client may already cancel the turn. A reply with a wrong key is
  refused whatever it decides.

**What the key costs.** A client that did not submit a turn cannot approve
that turn's calls. If you start a turn, leave it (close the terminal, lose
the connection, `//detach`) and attach again from a new `xshell`, you still
see its prompts, and you can deny them or end the turn, then submit the
request again. You cannot approve them. Turns that need no approval are
unaffected. For scripts, `xshell run --detach` prints the key and
`xshell wait` takes it back on the approval channel
([headless runs](headless.md)).

**Refused workflows.** Because of the descendant check, `xshell` cannot be run from
inside xshell itself:

- in a daemon-owned interactive process (a PTY job: a full-screen program or
  shell run from xshell), in a `$` command, in an agent's `run_shell`
  command, or in a script any of these runs. That includes
  `xshell run --detach`, `wait` and `status`;
- from a tmux or screen server first started inside an xshell PTY job.
  The server stays one of the daemon's descendants (on Linux through the
  subreaper), so every shell it later starts is refused too. Start the
  server from an ordinary terminal instead.

Each fails with `forbidden_descendant` (exit status 6). Run `xshell` from a
terminal outside xshell, or over SSH.

Remote clients over SSH are unaffected: `xshelld serve-stdio` and
`serve-pty-stdio` run on the remote host as the user, read that host's token
and present it for the client, so SSH remains the remote connection's
authentication. Terminal streams are claimed on an authenticated connection,
with the ticket the controlling client received.

**What this does not cover.** The descendant check is a speed bump, not a
boundary (F27 is partially corrected). A program the user runs outside
xshell can still read the token and connect, as it could edit any of the
user's files. On macOS, where there is no subreaper, a descendant that
double-forks to leave the daemon's process tree is re-parented to `launchd`
and can then run `xshell`. On Linux, a descendant can ask a process outside
the daemon's tree to run `xshell` for it: `systemd-run --user`, `at`, a tmux
server started elsewhere, or `ssh localhost`. A process that gets through
this way still cannot approve another client's calls, because it lacks the
turn's approval key. It can do the rest of what an attached client can:
submit its own turns (including `$` commands, which no approval covers) to
a session nobody is attached to, and change that session's model or
history. The key is also only as private as the submitting client's
memory: on Linux with `kernel.yama.ptrace_scope = 0`, a process of the same
user can read it there. Separating the agent's commands from the user's own
authority needs operating-system sandboxing
([H6](futureshell-status.md)).

## History compaction

Every provider request carries the full conversation, so an unbounded history
costs tokens on every step and eventually exceeds the model's context window.
`session_fabric.compaction` selects a compaction strategy. It runs before
**every** provider request — including each step of a multi-tool turn — and
again after a successfully completed turn. Guarding each request rather than
only the first one matters: tool results appended during a turn grow the
prompt mid-flight, and that is where context windows are actually exceeded. The
pre-request pass lets a restored session or a newly selected smaller-context
model recover immediately.

The pre-request pass is staged on a copy. Durable history is replaced only once
the provider has accepted the compacted request, so a failed or cancelled turn
cannot leave the transcript changed.

Strategies implement the `Compactor` trait in `xshell-execution` and operate
on whole turns — a `user` message through its final `assistant` reply,
including any tool calls and results — because OpenAI-compatible APIs reject a
`tool` result whose calling `assistant` message is missing. The leading
`system` message is always preserved, as is the most recent turn.

When whole-turn eviction cannot reach the budget on its own — the usual case
mid-turn, where the single in-flight turn is what overflowed — the built-in
strategy elides the *content* of oversized tool results, oldest first, and then
the model's reasoning replay. Eliding content keeps every message in place, so
no `tool_call_id` is ever orphaned and the transcript stays protocol-valid.

The built-in strategy is `max_history_bytes`: drop the oldest whole turns until
content plus tool-call arguments fit the budget. Bytes are a deliberate proxy
for tokens; exact counts are model-specific and not worth a tokenizer
dependency. Progressive summarization is a planned second implementation and
plugs in behind the same trait and config surface.

The budget is resolved per model. `session_fabric.compaction.max_history_bytes`
is the session-wide default; a model profile's own `max_history_bytes` takes
precedence because the appropriate depth follows that model's context window.
The value travels with the session's model binding, so `//model` switches and
remote daemons apply the budget of the model actually in use. A profile may
set `0` to disable compaction for that model.

A profile marks a model that takes images with `vision = true`. Images in
the conversation are then sent to it with the request; without the flag
they are sent as short text placeholders. See the
[agentic CAD plan](agentic-cad-plan.md#31-design) for the layout.

With a vision model, `//attach PATH` attaches an image file to your next
message (`//attach` lists pending attachments; `//attach --clear` drops
them). PATH names a file on the session host, as `//view` does: a relative
PATH is taken from the session's working directory, `~` is the home
directory there, and Tab completes it there. In a session on another host
that is the other host's file. To attach a file from the machine xshell runs
on instead, use `//attach --local PATH`; a relative PATH is then taken from
the directory xshell was started in, and the client uploads the file. The
agent also gets a `view_image` tool for looking at image
files in the working directory, such as renders its own commands produced.
`view_image` is read-only and is gated, confined and blocked like
`read_file`; policy entries name it like the other path tools
(`view_image: renders/*`). Images are decoded, scaled to at most 1568 px on
the longest edge and re-encoded as PNG by the session host before they are
stored or sent.

Only PNG, JPEG, GIF and WebP files of at most 20 MiB and 50 million pixels
are accepted. Each session keeps its images in its own store under `images/`
in the state directory, limited to 512 MiB and 2,048 images and removed when
the session is closed. Attaching needs the session fabric and a session whose
model has `vision`; the session host refuses it otherwise.

A profile can also declare the model's window with `context_tokens` (and
`reserve_output_tokens`, default 1024). When it does, the enforced budget is
additionally capped by what that window can hold — `(context_tokens − reserve −
1024 for tool definitions and template markup) × 0.9 × 3 bytes` — so a
`max_history_bytes` that is too large for the model cannot overflow it. The
conversion is deliberately pessimistic (3 bytes per token); the provider's own
measurement stays the final authority.

If the provider rejects a request anyway with `context_length_exceeded`, the
engine shrinks past the steady-state budget and retries that request once. The
shrink is durable on purpose: rolling it back would leave the session oversized
and failing identically on every later turn. When nothing can shrink further —
the current turn is itself larger than the window — the turn ends with a clear
error and the failure is recorded in the transcript.

Each compaction is reported to the client as a `history_compacted` execution
event and recorded in the audit log, so a reader of the trail can see from
which point the model no longer had the full transcript. A durable session
restored with a smaller budget than it was saved under is brought within
budget before its first provider request.

## Turn budget

Every agent turn draws from one budget for the whole turn, including any
subagents it starts. The limits come from a named profile:

| Limit | `default` | `relaxed` |
|---|---|---|
| Provider requests | 128 | 2,000 |
| Evaluated tool calls | 256 | 5,000 |
| Tool calls per response | 64 | 128 |
| Wall time | 1 hour | 8 hours |
| `run_shell` timeout | 60 seconds | 30 minutes |
| Automatic continuations | 2 | 50 |
| Tool output returned to the model | 8 MiB | 128 MiB |

- **Choosing a profile:** `--limits NAME` (or `XSHELL_LIMITS`), `//limits
  NAME` during a session, `limits = "NAME"` on a model profile, or
  `[agent] limits`, checked in that order. `//limits` alone shows the
  profile in effect and its values.
- **Defining profiles:** a table under `[agent.limit_profiles]` named
  `default` or `relaxed` overrides the fields it sets; any other name
  defines a new profile that starts from `default`. Durations are written
  like `"45s"`, `"30m"`, or `"8h"`.
- **The daemon's ceiling:** `xshelld` applies at most
  `[session_fabric.max_limits]`, whose unset fields take the `relaxed`
  values. A client asking for more is lowered field by field, and the CLI
  reports the limits that applied.

Calls past the per-response limit are refused and the turn continues;
exhausting any other limit fails the turn with a message naming it, and
follows the usual failure rules: rolled back if no tool ran, otherwise kept
with an execution record. The tool output limit (`tool_output_bytes`, in
bytes) counts each tool result as it is returned; the result that crosses it
is kept, and the turn stops at its next provider request or tool call.

The token limit (`tokens`) is off unless a profile or the daemon's ceiling
sets it:

- **What it counts:** the tokens the providers report for every response of
  the turn and its subagents: `input + output + cache_read + cache_write`.
  Cached input counts in full, so a long tool loop adds its whole prompt on
  every request.
- **When it stops the turn:** at the next provider request or tool call after
  the response that reaches it. That response is kept and the tool calls it
  asked for are refused. A request is never cut short, so a turn overruns by
  at most one response.
- **A response with no usage** stops the turn, because the limit could not be
  enforced. The Anthropic provider always reports usage; an OpenAI-compatible
  server reports it only when it sends a `usage` object in the stream, and the
  Ollama provider never does.
- **The ceiling:** a `tokens` value in `[session_fabric.max_limits]` applies
  to every turn, including one that asked for no limit.

A provider request that fails for a reason that may pass is sent again, up to
`provider_retries` times in a row (6 by default, 24 in `relaxed`, 0 for never):

- **What counts:** a timeout, a refused or dropped connection, a response cut
  off before its end, an error the provider reports mid-stream, a rate limit
  and a server fault. A request the provider refused for what it holds is not
  retried.
- **The waits:** 2 s, 6 s, 18 s, 54 s, 162 s, then 5 minutes each. The count
  starts over after a response arrives.
- **What the client sees:** a `provider_retry` event before each wait, with the
  attempt, the wait and the reason.
- **What is kept:** nothing from the failed response. Tools that already ran
  are not run again.
- **What ends it:** a cancellation, or the turn's wall time. Each retry is also
  a provider request.

## Shell commands: lifetime and environment

`run_shell` (model-authored) and captured `$` commands (user-typed, outside
a PTY) run in their own process group, and every wait, including reading
their output after the shell exits, is bounded by the same deadline and
cancellation:

- **Timeout or cancellation** kills the whole group, background jobs
  included, and reports the timeout or cancellation. Output already in the
  pipes is kept for a further 250 ms at most; the call does not wait for the
  pipes to close.
- **A background job that keeps the output pipes open** after the shell
  exits (`sleep 100 &`, or a build that leaves a daemon attached to its
  output) gets a 2-second grace, bounded by the remaining timeout, and is
  then killed with the group. The call returns the shell's exit status, the
  output collected so far, and a note that background processes were
  killed. To leave a job running, redirect its output away from the pipes
  (`server > log 2>&1 &`); such a job is not killed after a normal exit.
- **Limitation:** a process that leaves the group (`setsid`) is out of reach
  of the group kill. The call does not wait for it, but it can keep running;
  containing it needs an operating-system sandbox.

A running tool is therefore bounded by its timeout plus a short fixed
kill-and-drain allowance, so the turn's wall-time limit is overrun by at most
about that much.

`run_shell` commands do **not** inherit the daemon's environment. They get
only these variables, when the daemon has them: `PATH`, `HOME`, `USER`,
`LOGNAME`, `SHELL`, `LANG`, `LANGUAGE`, `LC_*`, `TERM`, `COLORTERM`,
`TMPDIR`, and `TZ`. Every configured provider credential variable
(`api_key_env` of the session's model, and of every model profile in the
loaded configuration) is removed even if its name is on that list. The
command's shell can still set variables from its own startup files (zsh reads
`~/.zshenv` even for `-c`). The list is a constant
(`AGENT_ENVIRONMENT_ALLOWLIST`, defined in `xshell-platform`); making it configurable
is a follow-up.

Captured `$` commands and interactive (PTY) commands are typed by the user,
so they keep the daemon's environment and run as a login shell, with two
exceptions. The provider credential variables are removed from them too: the
key is xshell's, not the command's. So are xshell's own `XSHELL_*` settings,
other than `XSHELL_COLOR` and `XSHELL_MARKDOWN`: they configure this xshell,
not a program run under it.

None of this keeps a value secret from a command. A command runs as the
daemon's user and can read the environment the daemon was started with
(`/proc/PID/environ` on Linux, `ps` on macOS), and a result it prints goes
to the provider, the transcript and the audit log like any other. The rules
above keep a key from being handed to every program by default. A secret
that commands must not learn has to stay out of the daemon's environment,
or the commands have to be confined ([shell sandbox](shell-sandbox.md)).

## Daemon budgets

Two limits apply across the whole daemon, whatever clients ask for:

| Setting | Default | Limits |
|---|---|---|
| `max_concurrent_turns` | 8 | Turns (agent or `$`) running at once across all sessions |
| `max_sessions` | 256 | Sessions kept at once, attached or detached |

```toml
[session_fabric]
max_concurrent_turns = 4
max_sessions = 64
```

- **Refusal, not queueing:** a turn submitted while the limit is reached is
  refused, as is a new session beyond `max_sessions`. Clients get the error
  code `capacity`; `xshell run` exits 6 (`unavailable`), meaning "try again
  later". A run that created its own session for the refused turn closes it
  again.
- **What holds a turn's place:** the turn, from acceptance until it ends. A
  detached turn waiting at an approval prompt still holds its place, so use
  `--approval auto` or `off` for unattended jobs.
- **Sessions:** sessions restored at startup are kept even beyond
  `max_sessions`; only new ones are refused. `xshell run` keeps each run's
  session unless it is `--ephemeral`, so a supervisor starting many runs
  should use `--ephemeral` or close sessions it no longer needs.

### Connections

These limits are fixed, not configured:

| Limit | Value |
|---|---|
| Connections served at once | 256 |
| Of those, from processes the daemon itself started | 32 |
| Time for a new connection to send its `open` request | 10 seconds |
| Time to finish a request once its first byte is sent | 30 seconds |

- **Refusal:** a connection beyond a limit gets the error code `busy` and is
  closed. A connection that misses a deadline is closed.
- **Idle connections:** a client that is sending nothing is not on a clock;
  only a request that has begun must be finished.
- **The client's side:** `xshell` gives a local daemon 10 seconds to answer
  its `open` request, and refuses a socket served by another user's process.
- **What the limits do not do:** they bound the threads and buffers clients
  can make the daemon hold. They do not keep the daemon available against
  another process of the same user that takes every place, because a process
  is not identified until it has opened a connection. The separate limit for
  the daemon's own descendants covers an agent's commands, to the extent
  that descendants can be recognized (see
  [Who may control the daemon](#who-may-control-the-daemon)).

Not yet budgeted (finding F10): a session's total use across turns, which
waits on persistent goals, and the size of a session's retained history,
which compaction bounds only when it is configured.

## Subagents

An agent can call `delegate_task` to run a subagent: a nested turn on the same
model, with a fresh conversation, the task as its prompt, and at most the
parent's tools (read-only by default, never `delegate_task` itself). The
subagent runs inside the parent's turn, with the parent's approval policy,
sensitive paths, cancellation, and budget. Its final message becomes the
parent's tool result; its transcript is not added to the session's history.

Over the protocol, every event the subagent emits arrives wrapped in a
`subagent` execution event naming it (`delegate-1`, …), between
`subagent_started` and `subagent_finished`. Its tool-call ids carry the same
scope (`delegate-1/<id>`). A `/` in an id a model chose is written `%2F`
(and `%` is written `%25`), so no agent can name a call inside another
agent's scope. An approval it needs is an ordinary pending
approval for the session, answered with the existing `approve` request using
that scoped id, so whichever controller is attached to the parent session
decides it. Answering `q` to a subagent's prompt aborts the whole turn. See
[the subagent design](subagents-design.md).

## Identity and attachment

- A session has a stable UUID. Its display name is unique within one daemon's
  `(host, user)` namespace.
- One client may hold the owner/controller attachment at a time.
- `operator` and `viewer` roles exist in the protocol but are rejected until
  explicit multi-user ACL sessions are implemented.
- Creating or switching sessions atomically acquires the destination before
  releasing the previous session, so a failed operation leaves the current
  attachment intact.
- Unexpected socket disconnect has detach semantics.

The daemon socket is mode `0600`; the state directory and host ID are mode
`0700` and `0600`. The daemon additionally refuses to start if the socket's
parent directory or the state directory is a symlink, is not owned by the
daemon's user, or is group/world writable, and it rejects any connection whose
peer UID (`SO_PEERCRED` / `getpeereid`) differs from its own. No API key values cross the session protocol. A model
binding stores only the name of the credential environment variable.

A client does not trust what a daemon reports about itself, since the daemon
may be on another host. Before a response is used or shown, the client checks
it:

- Identifiers (client, host and session IDs) hold only ASCII letters, digits,
  `-` and `_`.
- A session name follows the daemon's own rule for names. A host alias follows
  the daemon's rule for aliases.
- A host alias, a user name and the strings of a model binding hold no control
  character and no invisible or text-reordering character.
- Every session a daemon reports carries that daemon's host ID.

A response that breaks one of these is refused as a whole, and the error does
not quote the value. Error text from a daemon has no fixed form, so the client
removes control characters from it instead. Paths, which may hold any byte,
are escaped where they are shown.

## Lifecycle modes

| Mode | On detach | On daemon restart |
|---|---|---|
| `ephemeral` | Deleted | Deleted |
| `daemon` | Retained | Deleted |
| `durable` | Retained | Restored from disk |

Durable state is written to `sessions.json` through a same-directory temporary
file, `fsync`, atomic rename, and an `fsync` of the directory. Restored
sessions are always detached. A change that cannot be written is undone: the
request fails, and the live registry and a restarted daemon both keep the
previous state. Only the registry's metadata is undone, not effects an
operation already had; an agent or `$` turn in a durable session is recorded
as in flight before it runs, so a crash leaves an `outcome_unknown` record
instead of silence. Changes to sessions that are not durable are never
written.

Each finished agent turn also leaves a record under `turns/` in the state
directory (the 256 most recent are kept), which `xshell result --turn` reads
after a restart; see [headless runs](headless.md#long-running-jobs). Turns in
`ephemeral` sessions leave no record, and a recorded answer longer than
64 KiB is cut (the session's history keeps all of it).
The `xshelld serve-stdio` boundary exports only `fabric` descriptors and rejects
remote create, attach, switch, and named-close operations involving `host_only`
sessions.

## Per-user service management

`xshelld service` installs and supervises the daemon through the platform's own
per-user service manager, so a host keeps a session fabric across logins without
anyone leaving a terminal open.

| Command | Effect |
|---|---|
| `xshelld service install` | Write the unit, activate it, and report readiness |
| `xshelld service status` | Report the unit's state and whether the daemon answers |
| `xshelld service start` / `stop` | Load or unload an installed unit |
| `xshelld service restart` | Replace the daemon, draining its work first |
| `xshelld service uninstall` | Stop the service and remove the unit |

| Platform | Manager | Unit |
|---|---|---|
| macOS | `launchd` user agent | `~/Library/LaunchAgents/com.xshell.xshelld.plist` |
| Linux | `systemd --user` | `~/.config/systemd/user/xshelld.service` |

Everything is per-user. There is no system-wide unit, no root, and no inbound
network port, which is the same trust boundary the daemon's peer-credential
check already assumes. Units are written `0600`.

The unit runs the installing binary by absolute path and pins the configuration
file with `--config`. A launch agent or user unit does not inherit the shell
environment that normally supplies `XSHELL_CONFIG`, so an unpinned unit would
silently run the daemon against different settings than the user's own
invocations. Reinstall after moving the binary or changing which configuration
file is active.

`restart` asks the service manager to signal the running daemon rather than
start a second one, so the daemon performs its own graceful drain — the SIGTERM
path that stops admission, finishes agent, shell, and PTY work within a
deadline, and closes audit last. A restart still interrupts work the daemon
owns, including sessions belonging to other controllers attached to that host.

Both service managers return before they have finished acting: `launchctl
kickstart` reports success while the process is still being spawned through
`xpcproxy`, and `launchctl bootout` returns while the old service is still
listed. Each verb therefore waits for the state it asked for, bounded, rather
than reading status once.

A running process is not a reachable daemon — `xshelld` binds its socket after
launch — so `install`, `start`, `restart`, and a running `status` additionally
report whether the socket completes a handshake. Anything driving this remotely
needs that distinction before it tries to connect.

### Surviving logout

A per-user service is torn down with the user's session unless the platform is
told otherwise, which matters most for the case this exists to serve: a daemon
installed over SSH is useless if it dies with the installing connection.

- **Linux.** `systemd --user` stops the user manager when the last session ends.
  `install` reports this and names the fix: `loginctl enable-linger USER`.
- **macOS.** `launchd` user agents run only while the user has an active login
  session. A Mac with nobody logged in will not keep `xshelld` running, and
  there is no per-agent equivalent of lingering. `install` says so rather than
  implying a guarantee the platform does not offer.

## SSH transport

The client starts `ssh -T -- DEST xshelld serve-stdio` for control traffic.
OpenSSH retains control of destination parsing, host-key verification,
`~/.ssh/config`, agent use, and authentication. No agent forwarding is enabled
by xshell. The remote helper
automatically reads `$XSHELL_CONFIG` or `~/.config/xshell/config.toml` when
present, resolves the daemon socket, and proxies protocol requests to that
socket. Stdout contains protocol frames only; diagnostics use stderr.

### Another transport

SSH is the default and not the only carrier. `[session_fabric]
remote_transport` in the client's configuration names the program to start
instead, with its arguments:

```toml
[session_fabric]
remote_transport = ["ssh", "-T", "--"]   # the default
```

The client appends the destination, then the words of the command to run on
the other machine, and starts the result. Those commands are `xshelld
serve-stdio`, `xshelld serve-pty-stdio`, `xshelld probe`, `xshelld service
...`, and `uname -sm`. A transport has to:

- run that command on the machine the destination names, and join the
  command's standard input and output to its own, as a byte stream, in order
  and without loss;
- exit when the command does, with its exit status, and end the command when
  it is itself ended;
- keep its own messages on standard error;
- **authenticate whoever it carries.** The helper on the far side acts as the
  account it is run as and asks for nothing more, exactly as after an SSH
  login. A transport that lets anyone through lets anyone control that
  account's sessions.

A destination is one argument, never empty and never beginning with `-`.

This is an interactive stream: requests wait for replies, approvals time
out, and terminals are live. A carrier that stores and forwards with long
delays does not fit it. Work across such a link would be a different thing,
closer to messages passed between headless runs (a signed job out, a signed
result back, nothing that needs an answer in between), and is not designed
or built.

`xshelld probe` is the read-only discovery boundary for bootstrap tooling. It
emits one versioned JSON object containing the installed binary version, the
protocol version supported by that binary, and one of these running-daemon
states:

- `ready`, with the daemon protocol version, stable host ID, host alias, and
  OS user;
- `incompatible`, when the daemon rejects the probing binary's protocol;
- `rejected`, for another structured handshake rejection; or
- `unavailable`, when the configured Unix socket cannot be reached or does not
  complete a valid handshake.

An unavailable daemon is a successful probe result rather than a command
failure: the executable was discovered and returned actionable state. The
probe never creates, attaches, lists, or changes a session, and it does not
start or replace the daemon. Local probe I/O has a two-second deadline, so the
`//connect` bootstrap flow can inspect state before asking for installation,
upgrade, or service-start approval.

The session client can now run this probe over SSH with a bounded 64 KiB
response and a ten-second end-to-end deadline. It turns discovery into one of
six explicit controller actions:

| Remote state | Required action |
|---|---|
| `xshelld` absent | install |
| installed binary uses another protocol | upgrade or downgrade |
| compatible binary, daemon unavailable | start |
| compatible binary, daemon incompatible | restart |
| compatible binary and daemon | connect |
| structured non-version rejection | stop and report |

The decision itself is read-only. `//connect` preflights a remote host, proceeds
when it is ready, and otherwise reports the exact repair needed. It falls back
to the legacy direct stdio connection when an older helper cannot produce a
valid probe, preserving compatibility with already working deployments.

### Authorized remote repair

Two of those actions — **start** and **restart** — place no new bytes on the
remote host. They run an already-installed, already-compatible binary's own
[`service`](#per-user-service-management) verb, using the SSH authority the
controller exercises on every connect. `//connect` can therefore offer to
perform them, while install and upgrade remain out of scope pending the
deployment authorization contract.

The flow is: probe, describe, ask, repair once, re-probe, then connect. The host
is re-probed rather than assumed fixed, because a service manager reporting
success is not the same fact as a daemon answering the protocol — the remote
`service` verb waits for a handshake, and the controller confirms it
independently.

Authorization is explicit and separate from the agent approval policy.
`--approval off` expresses trust in the model, not authority to restart another
host's daemon, so a repair always prompts. A non-interactive controller cannot
answer and is told what to run instead of having the repair performed for it.
Declining is an ordinary outcome: it reports the same diagnosis and manual fix
the user would get if repair were unavailable.

The prompt states the blast radius before asking. A restart ends work the remote
daemon owns, **including sessions held by other controllers attached to that
host**. Only one repair attempt is made; repeating a repair that did not take
would just wait out the same timeout again.

The remote command is a fixed argument vector (`xshelld service start` or
`xshelld service restart`) passed to `ssh` after `--`, with the destination as a
separate argument. Nothing from the probe response reaches it. The repair is
bounded at 64 KiB of output and a sixty-second deadline — longer than the
read-only probe because it waits for the service manager to settle and for the
daemon to accept a connection. Remote output is sanitized before display.

An `xshelld` older than the `service` subcommand cannot be repaired this way;
the failure says so and names the manual fix.

The trusted-artifact foundation is implemented separately from remote
mutation. `xshell-release` accepts a configured HTTPS manifest URL and pinned
Ed25519 public key, verifies the signed release and exact controller
version/protocol, selects one of the detected macOS or static-musl Linux
targets, downloads with strict bounds, and verifies artifact size and SHA-256.
The release workflow builds both supported architectures for both operating
systems and signs their common manifest. `//connect` does not yet acquire or
install those bytes; presenting the verified release and applying it atomically
remain the next increment.

The proxy is deliberately stateless. Killing the SSH process closes its daemon
client connection, applying ordinary detach semantics while daemon-owned work
continues. The CLI keeps one connection per discovered host, aggregates their
catalogs, and accepts `HOST:SESSION` selectors in the same `//switch` path used
locally. New remote sessions use the remote user's home directory; local
filesystem resolution is never applied to a remote cwd.

The selector alias `local:NAME` resolves only against the controller's local
Unix-socket connection, even when another host is active. Command and path
completion for remote sessions uses a separate, unattached protocol connection
that the CLI uses only for completion. Completion scans the daemon's inherited
`PATH` and the active session cwd, refreshing its command catalog at most once
every 30 seconds, with a one-second daemon deadline and strict input, scan,
candidate, and filename limits. The daemon excludes control-character names
and shell-escapes insertions. The client does not check a remote daemon's
candidates again (F22, #138), so this holds for a daemon you trust. It does not launch a shell, evaluate input,
expand variables, or source shell startup/completion scripts.

This increment requires a compatible `xshelld` to already be installed and its
daemon to be running. Its protocol range must meet the controller's (see
[protocol versions](#current-boundary) above). Signed bootstrap installation,
reconnect backoff, and SSH connection multiplexing remain future work.

## Protocol operations

- `list`: return descriptors visible to this local daemon client.
- `create`: create and attach a session with initial model, cwd, history,
  persistence, visibility, and an optional tool selection.
- `attach`: attach only when the connection is currently detached.
- `switch`: atomically move the connection's attachment.
- `update`: replace the attached session's model, cwd, and history snapshot.
- `detach`: release control and apply lifecycle policy.
- `close`: delete a detached session or the caller's attached session.
- `submit`: start one daemon-owned agent or shell turn for the attached
  session, optionally with image references, requested limits, and an
  approval policy that can only restrict the daemon's.
- `events`: long-poll sequenced turn events from a replay cursor.
- `approve`: answer a particular turn/tool approval rendezvous. Approving
  takes the turn's approval key, which the `accepted` response to `submit`
  carried ([who may control the daemon](#who-may-control-the-daemon)).
- `cancel`: cancel the active turn by stable turn ID.
- `snapshot`: obtain completed model, cwd, and conversation state.
- `locate_turn`: find a turn by ID: the session running it, and its durable
  record once it has finished. Local clients only; the SSH proxy refuses it.
- `complete_shell`: return bounded executable/path candidates for a session.
- `view_source`: return a bounded UTF-8 resource resolved against the attached
  session cwd, with media type, length, and SHA-256 metadata.
- `view_image`: return an image file on the session host (PNG, JPEG, GIF or
  WebP by its header, at most 20 MiB) for the client to display.
- `attach_image`: store an image file read on the session host in the
  session's image store, for the next agent message. Needs a `vision` model.
- `upload_image`: store an image the client sends (at most 20 MiB) the same
  way. Needs a `vision` model.
- `pty_start`: start one session-owned interactive process and return its internal PTY ID and a
  one-time stream ticket.
- `pty_attach`: mint a one-time ticket at a bounded replay offset.
- `pty_claim`: consume a ticket on a dedicated daemon connection before binary
  framing begins.
- `pty_close`: terminate and reap the current session's interactive process.

`view_source` requires the requesting connection to own the active session.
The SSH proxy additionally rejects requests for `host_only` sessions. The
daemon reads only regular files, enforces a 4 MiB limit and three-second
deadline, and returns text through the existing authenticated stdio tunnel.
Rendering remains local to the controller. `view_image`, `attach_image` and
`upload_image` follow the same ownership and visibility rules, with a 20 MiB
limit instead of 4 MiB.

PTY creation requires the current attachment, and the SSH control proxy applies
the same `fabric` visibility check used for completion and viewing. The CLI then
starts `ssh -T -- DEST xshelld serve-pty-stdio`, submits the one-time ticket on
stdin, and switches to bounded binary frames. A ticket authorizes exactly one
stream claim. Stream closure detaches without terminating daemon-lifetime or
durable jobs; an explicit close, closing the owning session, or detaching an
ephemeral session terminates them. A 1 MiB per-job ring supports offset-based
replay. Protocol bounds and the terminal escape trust policy are documented in
[the PTY design](pty.md).

The CLI keeps a per-connection navigation history. After `//close` deletes the
current session, it first attempts to attach the previously visited session,
then the most recently active available session. It exits only when no session
remains. `//quit` instead detaches without deleting the current session.

One turn may run per session. Events are sequence-numbered and retained in a
bounded in-memory journal (8,192 events and 16 MiB per session). Disconnecting
detaches the controller but does not cancel daemon-lifetime or durable work.
On reattachment, the client replays missed events and then follows live output.
An approval-required turn remains paused until an attached controller answers
or cancellation occurs. Ephemeral sessions retain their existing delete-on-
detach behavior and therefore cancel in-flight work when detached.

Completed durable state is atomically checkpointed as before. The event
journal and active process are not yet restored across daemon restart. Future
context storage will use an append/checkpoint model rather than rewriting
large histories.

Execution credentials are resolved only in the daemon environment. Protocol
model bindings contain an environment-variable name, never its value.

A binding is the client's, but the credential is the daemon's, so the daemon
decides where it may go. It reads the `[models.NAME]` profiles of its own
configuration (only `provider`, `base_url`, and `api_key_env`) and accepts a
binding that names a credential only when one profile has the same provider,
`base_url` (the provider's default when the profile omits it; a trailing `/`
is ignored), and `api_key_env`. `OPENAI_API_KEY` with
`https://api.openai.com` is accepted without a profile, matching the client's
default for `--provider openai`. Any other binding with a credential is
refused when a session is created, when an update changes its binding, and
when an agent turn starts; the error names no variable. A binding without a
credential may name any endpoint.

A profile may take its credential from a command instead (`api_key_command`,
with `api_key_command_env` and `api_key_ttl`). The binding then carries only
`api_key_command: true` and the profile's name, never the command. The daemon
accepts it only when its own configuration has a profile of that name with an
`api_key_command` and the same provider and `base_url`, and it runs its own
command, outside every approval and sandbox that applies to agent commands.
One credential is cached per profile for the daemon's life and shared by every
session that uses the profile. Consequences:

- A remote host must list each keyed profile used on it in its own
  configuration; the controller's profiles do not authorize anything there.
- `--base-url` and `--api-key-env` on the command line work with a daemon
  only when they match one of its profiles.
- A session saved with a keyed binding fails its next agent turn if the
  daemon no longer has a matching profile; `//model PROFILE` rebinds it.

### Subagent models

A binding may name the models its session's `delegate_task` subagents run
on, in `subagents`: `default` for every subagent, and `inherit` for one
given its parent's tools (`"tools": "inherit"`), which can act and not only
read. An acting subagent without an `inherit` model uses `default`; a
subagent with neither uses the session's own model, as before. The bindings
in `subagents` name no subagents of their own, since subagents do not
delegate.

The model is chosen by the client that creates or updates the session,
never by the agent: `delegate_task` has no model argument. Each subagent
binding is held to the same credential rules as the session's, checked when
the session is created or updated and again when a turn starts, and the
error says which subagent model was refused. The daemon builds the
subagent's adapter itself and compacts the subagent's history for that
model. The `subagent_started` event and its audit record name the model,
when it is not the parent's.

The xshell CLI does not set subagent models yet; an embedding client, such as
a chat gateway, sets them on the binding it sends.

The client never carries a binding from one host to another. A binding it
adopts from a session (on attach, switch, or turn completion) is marked with
that session's host. `//connect` and `//new` on a different host use the
client's own profile of the same name instead, or the model the client
started with when it has no such profile.

The OpenAI-compatible adapter sends a key only over `https`, or plain `http`
to `localhost`, `127.0.0.0/8`, or `::1`; the Ollama adapter sends none. No
adapter follows HTTP redirects: a redirect fails the request with its status.

## Reserved evolution

Further federation work will add signed bootstrap installation, connection
health/reconnect state, and discovery without exposing transcript contents.

Multi-user sessions will be a distinct access mode with an explicit ACL.
Owner, operator, and viewer authorization will be enforced by the daemon, with
operator commands restricted by session policy and every action attributed to
an authenticated principal.

Context management will add status, explicit compaction, checkpoint, restore,
and fork operations. Summaries will retain provenance to source messages, and
all compaction/checkpoint actions will be auditable.
