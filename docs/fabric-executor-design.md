# Per-user executors: design and staged plan

**Status:** stages E1 to E2c, A1, E4a and E4b are implemented: the
agent's `run_shell` commands, all of its file tools, the files a person
asks to see and the check of a session's working directory go through an
executor, which a same-account daemon starts for itself. Sessions have an
owner (E3a). Everything from E3b on is proposed and not built.
**Updated:** 1 January 2027. The decisions of 31 December are in §11.

## 1. Summary

Today `xshelld` runs as the person who uses it. It decides which agent tool
calls run, records them, holds the model credentials, and also runs the
commands, all under one account. The agent's commands therefore have the
authority of the account that holds the policy, the credentials and (in a
same-user audit deployment) the audit log.

This design separates deciding from doing:

- **`xshelld` decides and records.** It runs under its own account. It holds
  the approval policy, the limits, the model credentials and the audit
  session. It never runs an agent's command itself.
- **A per-user executor does.** Each person runs a small process,
  `xshell-executor`, as themselves. It runs what the daemon has approved, as
  that person, with whatever access that person has and no more.

Every action is approved and logged by the daemon and carried out as the
user. A command the agent runs cannot read the daemon's credentials or
policy, and cannot write the audit log, because it runs under a different
account from all three.

The executor needs no privilege. Nothing in this tier is set-user-ID and
nothing runs as root. A later tier (§10) adds a privileged launcher for
hosts that must run work for people who have no executor running.

This is not containment. A command still runs with all of the user's own
access. Containment is the separate design in
[shell-sandbox.md](shell-sandbox.md), and the executor is where its
enforcement will run (§9).

## 2. Why not the alternatives

**The daemon runs commands under its own, separate account.** Commands could
then attack the daemon directly, since they share its account. The daemon
would also have to decide what each person may reach, and re-implement the
operating system's permission checks to do it.

**A set-user-ID helper, or a root service that switches user.** This gives
the same split, but something privileged must exist, and a daemon that is
compromised can then run anything as any permitted user. It is the right
tool for unattended multi-user hosts and is kept as a later tier.

**The client runs the commands.** The interactive client already runs as the
user. But a headless run or a detached session has no client attached, and
the client is also what answers approval prompts, so the thing that approves
and the thing that acts would be one process.

## 3. Who trusts whom

Three accounts in a high-security deployment:

| Account | Runs | Can reach |
|---|---|---|
| The service account | `xshelld` | Policy, limits, model credentials, session state |
| The auditor's account | `xshell-auditd` | The audit logs and signing key |
| Each person | `xshell`, `xshell-executor`, and every command the agent runs for them | Their own files |

What each side checks, using the peer credentials the kernel reports for a
Unix socket (`xshell_platform::peer_uid`), never anything a peer says about
itself:

- The executor serves only the service account. A connection from any other
  account is closed before a request is read.
- The daemon uses an executor only if the account that serves the socket is
  the session owner's. Otherwise the call fails.
- The daemon accepts clients only from accounts on a configured list, and a
  session belongs to the account that created it (§6).

**What this protects.** The agent cannot change the policy that governs it,
cannot read the model keys, and cannot alter or stop the audit record. A
different client, or a different configuration file, changes nothing that is
enforced, because enforcement is in the daemon.

**What it does not protect.**

- The user's own files and credentials. The agent acts as the user.
- **Self-approval (accepted for now, §11).** The agent's commands and the client that
  answers approval prompts run under the same account. Today the daemon
  refuses control connections from its own descendants (F27), and the
  per-turn approval key is the stronger control. With an executor, the
  agent's commands are the executor's descendants, not the daemon's, so the
  descendant rule no longer covers them and the approval key carries the
  whole weight.
- **A person who is an administrator.** If the person can become root, so
  can a command that captures how: a changed shell start-up file, or a
  program put ahead of `sudo` on the path. Separate accounts hold only for
  as long as the agent never learns the person's administrator password.
  Where that matters the person's everyday account should not be an
  administrator at all. The profile refuses the cases it can see (§12) and
  warns about this one.
- A person attacking their own executor. They can replace it, and gain
  nothing: it only ever had their own access. The daemon's record of what
  was requested and approved is unaffected. The executor's own record (§8)
  would then be missing, which a reviewer can see.
- The daemon itself being compromised. It can then ask any connected
  executor to run anything. This tier limits that to people whose executor
  is running; the privileged tier in §10 would not.

## 4. The executor

`xshell-executor serve` runs as the user, as a login agent on macOS and a
user service on Linux. It:

1. Binds its socket in the rendezvous directory (§5).
2. Accepts a connection, checks the peer is the service account, and
   otherwise closes it.
3. Reads one request: what to run, where, and with which settings.
4. Runs it in a new process group, as the user, relaying input and output.
5. Stays in place as the command's supervisor. The daemon cannot signal
   another account's processes, so stopping a command, on a time limit, a
   cancellation or a dropped connection, is the executor's job. When the
   connection closes for any reason, the executor ends the whole process
   group.

One connection carries one command. There is no multiplexing: closing the
connection is how a command is abandoned, and it cannot be ambiguous which
command that was.

**What a command leaves running.** A command can exit and leave processes
behind in its group, such as a server started with `&`. The executor
reports the exit at once, marked as lingering, and keeps the connection
open for as long as any of them runs. Output they still write follows;
when nothing holds the command's output any longer the executor says so;
and when the last of them exits it closes the connection. Closing it from
the other side ends them.

The relay cannot both exit with the command's status and keep that
connection. So on a lingering exit it hands the connection to a small
holder process in its own process group, and exits. To the engine this
looks exactly like a shell that left a process behind: the relay has
exited, and its group still has a member. The engine's existing rules then
apply unchanged. A process still holding the output is ended after the
grace, with a note. One that holds no output becomes a job, which lasts
until the agent stops it or the turn ends. Either way the engine ends the
relay's group, the holder with it, the connection closes, and the executor
ends the real processes.

**Environment.** A command gets the same allowlist a command gets today
(`AGENT_ENVIRONMENT_ALLOWLIST`: `PATH`, `HOME`, the locale and a few more),
drawn from the executor's environment, which is the person's, not the
daemon's. A token the executor happened to be started with is therefore not
handed to every command, as now (F18). The request may add or replace
variables from a short fixed list (`TERM`, `LANG`, `LC_*`, `COLUMNS`,
`LINES`, `NO_COLOR` and the `XSHELL_*` variables the tools set). The
daemon's environment never reaches the command.

**Shell.** Unless the request names one, the command runs with the
executor's own `SHELL`: the person's, not the service account's.

**Working directory.** The executor changes to the requested directory
itself. The daemon may not be able to enter it at all, so the daemon never
tries (§7).

**Limits the executor applies whatever it is asked.** It refuses to run when
it is itself root. It applies a ceiling on concurrent commands. A request it
cannot parse, or that is too large, is refused without running anything.

## 5. How the daemon reaches an executor

Where an executor listens depends on the profile. In both layouts the
socket itself is connectable by anyone, because a person cannot grant access
to one other account without sharing a group with it. Access is decided by
the peer check in §3, not by the file's mode.

**Standard: one shared directory.** The executor listens on
`<rendezvous>/<uid>.sock`. The directory is world-writable with the sticky
bit, like `/tmp`: anyone may create their socket there and nobody may remove
another's. Another account can create `<uid>.sock` first. The daemon then
finds the wrong account serving it and refuses, so this can deny service to
that person but cannot run anything or receive any request. That is accepted
for a Standard deployment, where the accounts on the machine are the
owner's own.

**High security: one subdirectory per person.** The executor listens on
`<rendezvous>/<uid>/executor.sock`. The rendezvous directory is not writable
by anyone but its owner, and each person's subdirectory is owned by that
person and writable only by them, so no other account can occupy the name.
The subdirectory is created when the person is enabled (below), which is the
one step that needs root, since it creates a directory for one account
inside a directory that account cannot write.

**Enabling a person.** `xshelld adduser USER` (the name is provisional) is
run once per person on a high-security host. It:

1. creates the person's rendezvous subdirectory, owned by them;
2. adds their account to `[session_fabric] client_uids`;
3. adds their account to the accounts `xshell-auditd` serves, for the
   executor's own record (§8);
4. prints how to start their executor at login.

It also says what it grants: the person's sessions use the session host's
model credentials, which belong to the host and not to whoever set it up.

It changes nothing else, and running it again for the same person is
harmless. A matching `deluser` removes the three entries. A Standard
deployment does not need it.

**The relay.** `run_shell` today builds a command line and supervises the
process it starts. The seam between the two is `ShellRunner`
([shell-sandbox.md §8](shell-sandbox.md#8-the-runner-seam)). An executor
runner returns a command line that starts `xshell-executor relay`, a small
process under the service account that connects to the user's executor,
checks who serves it, sends the request and copies the streams. It exits with
the command's status.

Everything the engine does after spawning is unchanged: bounded output, the
time limit, cancellation and the linger grace all act on the relay. Ending
the relay closes the connection, and the executor ends the real command.
The engine does not need to know that the command ran elsewhere.

## 6. Clients from other accounts

Today the daemon accepts only its own account
(`require_same_user`), and a client proves itself with a control token it
reads from a file only that account can read. Neither survives the split.

- `[session_fabric] client_uids` lists the accounts that may connect. An
  account on the list is authenticated by its peer credentials; the control
  token remains only for a same-account deployment.
- Each session records `owner_uid`, set from the connection that created it
  and never from the request. A client sees, attaches to and controls only
  sessions it owns.
- A session's commands go to its owner's executor and no other.
- The client stops requiring that the daemon is its own account
  (`require_own_daemon`, F26). It instead requires the account named in its
  configuration as `[session_fabric] service_uid`.
- A client configured this way does not run turns locally. `required = true`
  becomes the only valid setting, so a turn cannot bypass the daemon.

- The daemon's own socket can no longer sit in its state directory, which
  only the service account can enter. It moves to a directory every client
  can reach and only the service account can write, and it is connectable
  by anyone: who is served is decided by `client_uids` on the peer's
  credentials, as the executor does (§5). The control token beside it goes.
- The client's configuration is the person's own file. Setup writes the
  socket and `service_uid` into it when it enables them. A person can edit
  it, and gains nothing: it chooses which daemon their client talks to, not
  what that daemon allows.

**Built so far (E3a): sessions have an owner.** The daemon takes each
connection's account from its peer credentials and records it on the
sessions that connection makes. It lists, attaches and closes among the
owner's sessions only; a request that names another account's session by
ID is answered exactly as for a session that does not exist; and names are
unique among one owner's sessions, so a name in use by someone else is
neither an obstacle nor a disclosure. Owners other than the daemon's own
account are stored with the sessions; a stored session without one belongs
to the account the daemon runs as. Since the daemon still admits only its
own account, nothing changes for anyone yet: this is the rule the rest
stands on.

- The owner stays on the daemon's side. A client sees only its own
  sessions, so there is nothing for a descriptor to tell it, and the
  session protocol does not change for this.
- The record of a finished turn names its session and not an owner. Once
  the session is closed, the record is shown only to the account the
  daemon runs as. Records gain an owner with E3b.

**Built so far (E3b, first part): each owner's executor.** Still with no
other account admitted, so nothing changes for anyone yet.

- A session's commands and files go to its owner's executor and to no
  other. For the daemon's own account that is the executor it has always
  used. For any other account it is the one that account runs at
  `<rendezvous>/<uid>/executor.sock`
  (`[session_fabric.executor] rendezvous`), which must answer as that
  account.
- With no rendezvous configured, or with executors off, the daemon does
  nothing for another account: no session is made and no turn runs. It
  never does for one account by another's executor, or by itself.
- `~` for another account is that account's home from the account
  database, in a session's directory and in a file or image it asks to
  see.
- What the daemon would still carry out itself, as its own account, is
  refused for another account until E5: `$` commands, interactive
  programs and shell completion. The skill store is managed by the
  daemon's own account only; other accounts may list and verify.

**Still to build (E3b, second part):** admitting the accounts in
`client_uids` by their peer credentials, the socket's place and mode, an
owner on the record of a finished turn, and `service_uid` on the client.

## 7. Everything else the daemon does to the user's files

Shell commands are the smallest part. The daemon touches the user's files in
other places, and each must move to the executor, or the daemon would act on
the user's files with its own identity, which is wrong in both directions:
it may lack access the user has, and it may have access the user lacks.

| What | Today | With an executor |
|---|---|---|
| `run_shell`, `$` commands | The daemon spawns the shell | Relay to the executor (E2) |
| `read_file`, `list_directory`, `view_image`, `write_file`, `edit_file` | The daemon opens the path, with a link-safe walk and the sensitive-path rules | The executor does the walk and the open; the daemon applies policy to what the executor reports (E4) |
| The session's working directory | The daemon checks and follows it | The executor resolves it (E4) |
| Context files (`XSHELL.md`) | The daemon reads them | The executor reads them (E4) |
| Interactive programs (PTY) | The daemon owns the terminal | The executor owns it and relays (E5) |
| Shell completion | The daemon lists paths | The executor lists them (E5) |
| Signed skills | The daemon's own store | Unchanged: the store is the service account's, which is an improvement, since no command can alter it |

For the file tools the order matters. The sensitive-path and blocked-path
decisions are made on the path the walk actually opened, and the read uses
that same open object, so nothing can be swapped between the check and the
read (F5).

**Reads: the executor hands over the open descriptor (E4a).** The executor
does the confined walk and the open, as the person, and passes the daemon
the open descriptor itself over the socket, with the path the walk took and
the identities it passed. It sends no content and applies no rule. The
daemon classifies and blocks from what is reported, asks for approval where
that is needed, and then reads from the descriptor it was handed.

- The check-then-read guarantee is the one the daemon has today, because
  the descriptor it decides about is the one it reads.
- The daemon checks what it was handed for itself: the object must be of
  the kind it asked for, and must be the one the report names.
- A path resolves or fails through an executor exactly as it does directly,
  message for message; a test compares the two across the refusals.
- With no executor answering, the read fails. Nothing else opens the file.

A descriptor gives the daemon a way to read a file its own account could
not open. That is the purpose, and it widens nothing: a daemon that can ask
an executor to run a command could already read any file the person can.

**Writes: the executor holds the write and carries it out (E4b).** A
descriptor does not carry over for writes. Creating a file through a
directory the executor opened would be checked against the daemon's
account, and the file would belong to the service account. So a write is
in two steps on one connection:

1. The executor resolves where the write would land, by the same code the
   daemon uses for itself, and reports it: the path, whether the file
   exists, the identities on the way. It changes nothing, and holds what it
   resolved.
2. The daemon classifies and blocks from the report and asks for approval
   where that is needed, for as long as that takes. Then it sends the
   content and says to write, and the executor writes, as the person.

For a change in place (`edit_file`) the executor sends the existing text,
the daemon works out the new text, and the executor writes it over the
file it read.

- What is written is what was resolved and approved, because the executor
  holds the resolved target across the wait: a directory moved or a file
  created in the meantime fails the write, as it does directly (F37).
- If the daemon decides against the write, or goes away, the connection
  closes and nothing has changed, not even a directory.
- A write resolves or is refused through an executor exactly as directly,
  message for message; a test compares the two.
- The file belongs to the person, with the mode a direct write would give.

**The rest of what the daemon opened (E4b).** Three more things went
through the daemon's own account, and now go through the executor by the
same open-and-hand-over as the read tools:

- **A session's working directory.** Checked when a session is made, moved
  or restored, and before each agent turn. The executor resolves and opens
  it, and the path it reports is the session's directory. With no executor
  answering, no session is made and no agent turn starts.
- **A file a person asks to see** (`//view`), anywhere they can read, not
  only under the session's directory.
- **An image a person attaches or views** by a path on the host.

`~` in these is still the daemon's own home directory, which is the
person's only while the two are one account. It becomes the owner's with
E3b, when another account can own a session.

The stock daemon has no context-file provider, so there is nothing of that
kind to move. A provider compiled into another program reads what it reads
as that program.

## 8. Audit

The daemon records each request, decision and result as it does now.

In addition the executor opens its own audit session and records what it
actually started: the command, the directory, the resolved program and the
exit status, keyed by the daemon's call id. Two independent records of each
action then exist, written by different accounts. A daemon that reported one
command and ran another would show as a mismatch, as would an action with no
executor record.

`xshell-auditd` already limits who it serves with `--allow-uid`; setup adds
each person's account alongside the service account.

## 9. Containment

The executor is where a contained session's commands will be wrapped. The
macOS sandbox profile and the Linux equivalent in
[shell-sandbox.md](shell-sandbox.md) are applied by whatever starts the
command, and under this design that is the executor. The session's roots
travel in the request. Nothing in this document changes that design; it
gives it a place to run that the agent's commands cannot reach.

## 10. A later tier: a privileged launcher

For a host that must run work for people with no executor running, a root
service, or a set-user-ID helper that only the service account may run,
would start an executor for a named account on demand. It speaks the same
protocol, so nothing above it changes. It is deliberately not first: it adds
privileged code, and a compromised daemon could then act as any permitted
account at any time.

## 10a. Not designed: work across a link that is not there

A client reaches another machine's daemon over an interactive stream, SSH
or another program that keeps the same contract (`remote_transport`,
docs/session-fabric.md). Where the link stores and forwards, or is there
only some of the time, that does not work: requests wait for replies,
approvals time out, terminals are live.

Work across such a link would be a different thing, closer to messages
passed between headless runs than to a session: a job sent out signed, run
where it arrives under a policy in which whatever would ask is denied, and
a signed result sent back whenever a path exists. Who signs, and what a
host accepts from whom, replace the peer credentials everything here
rests on. It is an aspiration, not a plan: nothing here is built for it,
and nothing here should make it harder.

## 11. Decisions and what stays open

Decided on 31 December 2026:

1. **Self-approval is accepted for now.** The per-turn approval key held by
   the submitting client is the control. The design keeps room for a
   stronger approver that the agent's account cannot reach, a second device
   or a second account: an approval is already a separate request carrying
   its own key, so who may send one can be narrowed later without changing
   how a turn runs.
2. **Rendezvous layout by profile.** One shared sticky directory for home
   lab; one subdirectory per person for high security, created by the
   one-time enabling step (§5).
3. **No executor, no run.** A turn whose owner has no executor running
   fails with a message saying so. Nothing starts an executor on demand in
   this tier.
4. **One code path.** A Standard deployment uses the executor too, with the
   daemon and the person as the same account. Once E2 to E5 are in, the
   daemon's own direct spawning is removed rather than kept as a second
   path.
5. **The environment list in §4 stands** as a starting point.

Decided on 31 December 2026, later the same day:

6. **A same-account daemon starts its own executor.** An existing Standard
   install has a daemon and no executor, so without this every turn would
   fail after an upgrade. When the daemon and the person are one account
   and no executor answers on the socket, `xshelld` starts
   `xshell-executor serve` as its child and uses it. Nothing has to be
   installed and nothing needs root. It is still one code path: every
   command goes through a relay and an executor, and only who started the
   executor differs.

   - The executor is given the daemon's pid and exits, ending its commands,
     once the daemon is no longer its parent, however the daemon ended.
   - An executor that already answers is used as it is, so one installed as
     a service of its own takes precedence.
   - Because the executor is the daemon's child, the agent's commands are
     still the daemon's descendants, and the rule that refuses control
     connections from descendants (F27) keeps covering them. A Standard deployment
     therefore does not lose that protection; a separate-account deployment
     does (§3).
   - A daemon under a separate account never does this. It cannot become
     another account, and a missing executor stays a failure there.

7. **The executor is built into `xshelld`, and is the default.** A daemon
   starts its own executor by running itself again as
   `xshelld executor serve`; the relay and the holder are the same program
   too. No second program has to be shipped or installed, so the release,
   which is one signed `xshelld` per platform, and `cargo install` are
   unchanged. The separate
   `xshell-executor` program remains for an executor run as a service of
   its own, and `[session_fabric.executor] program` selects it.

8. **The direct path is deprecated, and kept for three cases for now.** A
   daemon starts commands itself only when it cannot use an executor, and
   says so prominently each time it starts:

   - it runs as root, where an executor refuses to run;
   - it was built into another program through `run_with_args`, which may
     not pass `executor ...` through when run again, and no `program` is
     configured;
   - `[session_fabric.executor] enabled = false`.

   E9 removes the direct path. A daemon in one of these cases will then
   refuse to start, which is what the message says.

**A Standard deployment needs no root.** The daemon and the executor are ordinary user
services, or a foreground process each, and the socket lives in the
daemon's own state directory. The one step that can need an administrator
is unrelated to executors and exists today: keeping a user service running
after logout on Linux (lingering).

Still open:

- **What a second approver looks like** (decision 1): its protocol, and
  whether high security should require it.
- **Starting an executor for someone who is not logged in** (decision 3):
  lingering on Linux, and whatever macOS allows outside a login session.
  The privileged tier in §10 is the other answer.
- **Existing sessions at the switch to high security.** Proposed in the
  onboarding design: start empty and leave the old sessions in the person's
  account.

## 12. The high-security profile

The two profiles are called **High security** and **Standard** wherever a
person sees one. Standard is the same-account deployment this document
earlier called a home lab.

`[session_fabric] profile = "high-security"`. The daemon checks these when
it starts and refuses to start if any fails, naming each one:

- It is not root, and no entry in `client_uids` is its own account.
- `client_uids` is not empty.
- The rendezvous directory is the per-person layout: it is not writable by
  any account but its owner, and each listed client has a subdirectory that
  only that client can write.
- Auditing is enabled and required, and the account serving the audit
  socket is neither the service account nor any client account.
- The approval ceiling is not `auto-sensitive`, and `auto` is accepted only
  with the always-ask rules in place (stage A1).
- No model profile reads a credential that a client account could read.
- **Nothing the daemon runs can be replaced by a client.** Its own program,
  every directory above it, its configuration file, its service definition
  and the program of each `api_key_command` are ones no client can write
  or replace. A client that could would have the credentials at the next
  restart. The test is whether a client can write, not who is named:
  - the owner is not a client account;
  - if the group may write, no client is in that group;
  - others may not write;
  - and an access-control list, which can grant more than those bits say
    (macOS), is either evaluated the same way or refuses the check.

  The daemon works this out from what it reads; it cannot try a write as
  someone else. Ownership by a group a client is in is not itself a
  failure: `/Library/Application Support` is `root:admin` on macOS and
  the group cannot write there.
- **No client is in a group equivalent to root.** The list is fixed per
  platform, such as `docker`, `lxd` and `disk` on Linux. Group membership
  is readable by anyone, so the daemon can check it.

At run time, a turn whose owner has no executor is refused; it is never run
by the daemon instead. So is a `$` command or an interactive program, until
those run through the executor (E5): the daemon starting one would start it
as the service account.

**What only setup can check.** Whether a client can use `sudo` without a
password is not readable by the service account, so the daemon cannot check
it. Setup, which runs as an administrator, refuses to continue when a
client can, and `--check` repeats the test. It can change afterwards
without the daemon noticing, and the documentation has to say so.

**Upgrades.** Once the programs belong to an administrator, so does every
upgrade of them. Setup is also the upgrade path.

The setup wizard writes this profile or a Standard one. The checks do not
depend on the wizard having run. What a person sees when they turn the
profile on is a separate design (rdevaul/xshell#238).

## 13. Stages

| Stage | What | Depends on |
|---|---|---|
| E1 | `xshell-executor`: `serve` and `relay`, the request and stream protocol, peer checks both ways, process-group supervision, tests | — |
| E2 | Executor runner behind `ShellRunner`; `[session_fabric.executor]`; `run_shell` through it; the daemon starting its own executor in a same-account deployment | E1 |
| E2b | Processes a command leaves running behave as on the direct path: ended after the grace if they hold its output, otherwise jobs | E2 |
| E2c | The executor built into `xshelld`; on by default; the direct path deprecated and kept only for root, embedding programs and `enabled = false` | E2b |
| E3a | Sessions have an owner, taken from the connection's peer credentials; listing, naming and every request are per owner | — |
| E3b | Clients from other accounts: `client_uids`, each owner's executor, `service_uid` on the client, the socket's place | E3a |
| E4a | The read-only file tools through the executor: it opens and hands over the descriptor, the daemon decides and reads | E1 |
| E4b | Writes through the executor: it resolves and holds the write, the daemon decides, the executor writes. Also a session's working directory, and the files and images a person asks to see | E4a |
| E5 | `$` commands, interactive programs and completion through the executor | E1 |
| E6 | The executor's own audit record | E1 |
| A1 | Always-ask rules in the approval policy: calls that prompt even in `auto`. Implemented as the `always_ask` list ([approval policy](session-fabric.md#approval-policy)); the baseline list the profile requires comes with E7 | — |
| E7 | The high-security profile's start-up checks; `$` commands and interactive programs refused unless E5 is in | E3b, E4b, E6, A1 |
| E8 | Setup: accounts, services, the rendezvous directory, profiles, and enabling a person (`adduser`) | E7 |
| E9 | Remove the daemon's direct spawning; a daemon that cannot use an executor refuses to start | E2c, E4b, E5 |

**Trying E1 by hand.** As the person, with `SERVICE_UID` the account the
relay will run under:

```sh
xshell-executor serve --socket /tmp/xshell-exec/$(id -u).sock --service-uid SERVICE_UID
```

As that service account, with `OWNER_UID` the person's:

```sh
xshell-executor relay --socket /tmp/xshell-exec/OWNER_UID.sock \
    --expect-uid OWNER_UID --cwd /some/directory 'id -u; pwd'
```

The command prints the person's uid, not the service account's, and runs in
a directory the service account may be unable to enter.

**When a daemon is killed.** It cannot end its executor, which notices a
moment later and exits; until then it still answers. The daemon started
next in that state directory would take it for an executor someone runs for
it, and be left with none. So a daemon records the pid of the executor it
starts, and the next one tells that process to go, if it is the one
answering, before starting its own. An executor a person runs themselves is
not recorded and is left alone.

**What runs through an executor so far.** The agent's `run_shell` commands
and its file tools, the check of a session's working directory, and the
files and images a person asks to see, go through an executor, which the
daemon starts for itself when none answers (§11, decision 6). Not yet
through it: `$` commands a person types, interactive programs and shell
completion (E5).

**When an executor ends.** A daemon checks several times a second that the
executor it started is still there, and starts it again if it has ended,
saying so. In between, a command, a read or a write fails, no agent turn
starts and no session is made, each saying no executor answers. An executor that ends five times without getting going is
not started again, and the daemon says that commands and reads will fail
until it is restarted. An executor the daemon found already running is not
the daemon's to restart: whatever started it is expected to, and until then
commands and reads fail.

With E2c an executor is the default and needs nothing installed (§11,
decisions 7 and 8).
