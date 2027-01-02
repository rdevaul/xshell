# High-security onboarding: design

**Status:** proposed. Nothing here is built. It describes what a person sees
when they turn on the high-security profile, and what that needs from setup
(stage E8 of [per-user executors](fabric-executor-design.md)). It adds no
enforcement of its own: the daemon's start-up checks (§12 there) decide
whether a deployment is high security, whatever this flow did.
**Updated:** 1 January 2027, after the review on #238.
**Written by:** Claude (Opus 5.6, working for Garrett as the xshell UI
session), https://claude.ai/code/session_01T1qhiaHm86jveTLf5GDB2p

## 1. Summary

- One question, one administrator password, one checklist, one test.
- **Written for local models first.** xshell is designed for local inference,
  where there is usually no API key, so the screens are about the agent's
  rules and the log. Keys appear only for someone who has one.
- **Model API keys, if any, move by themselves.** Replacing them is the
  person's choice, mentioned once at the end.
- The switch happens only after the new deployment passes its test. Until
  then the person's existing setup is stopped but unchanged, and a failure
  starts it again.
- High security is not offered until E5, E7 and E8 work. An option that looks
  like protection and is not is worse than none, and before E5 a
  high-security daemon refuses `$` commands and interactive programs, which
  would look broken.
- "Standard" is the name for the other profile everywhere a person sees one.

## 2. Model API keys

A local model usually has no key, and then none of this section applies and no
screen mentions keys. It is for a hosted provider, or a local server that
asks for a key.

In a standard deployment `xshelld` and the agent's commands run as the same
person, so a command could read the model API key. In high security only the
service account can. Setup makes that change itself, and asks only for a key it
cannot find:

| The credential | What setup does |
|---|---|
| A key in a file or an environment variable | Moves it to storage only the service account can read |
| An `api_key_command` that only prints a file | Moves the key in that file |
| Any other `api_key_command` | Checks that it works as the service account, and if not, names the profile and what the command is missing |
| The key cannot be found | Asks for it; the current one is fine |

Moving a key protects it from then on. It does nothing about a copy taken
before, which only a new key would. Whether that matters is the person's
decision: forcing new keys on everyone would make turning on high security a
chore, and would put people off the protection it does give. So setup says it
once, in one line, after everything works (§3.5), and never blocks on it, asks
about it or repeats it.

## 3. What the person sees

The wording below is the proposal. Names and paths are provisional.

### 3.1 The choice

```
How should xshell protect this machine?

› Standard        runs under your account, nothing to set up
  High security   the agent can't change its own rules, or the log
                  of what it did

High security needs your administrator password once.
```

Standard stays the default.

### 3.2 The plan

Shown before the password is asked for. Nothing has changed yet.

```
This will:

  1  install xshell's services where the agent can't replace them
  2  create two accounts: one for xshelld, one for the log
  3  stop the xshell you have now, and anything it left running
  4  start a command runner in your account, for what the agent runs
  5  run a test, then switch this xshell over

Your files stay where they are, and the agent still works as you.
Your chats so far stay in your account. High security starts with none.
If a step fails, you go back to the setup you have now.

⏎ continue   esc cancel
```

The command runner is the person's [executor](fabric-executor-design.md). In
high security the daemon never starts one, and refuses a turn without it, so
the test in step 5 depends on step 4. Running setup also enables the person
who ran it: their executor directory, and their account on the daemon's and
the auditor's lists.

Setup stops before this screen, having changed nothing, if it finds a way
around the separate accounts. It names the one thing to fix:

```
High security won't protect this machine yet.

Your account is in the docker group, which can do anything an
administrator can, so the agent could too.

Use rootless Docker, or remove your account from the group, then
try again.
```

People who run local models are often in that group, so this message needs as
much care as the screens for when it works. Passwordless `sudo` gets the same
treatment.

With keys to move, a step before the test says which: `move your model API
keys: OpenRouter`.

### 3.3 The password

```
Your administrator password

Used once, to create the accounts and install the services.
xshell doesn't keep it, and the agent never runs as administrator.

Password: ▌
```

### 3.4 The checklist

```
✓ Services installed
✓ Accounts created
✓ Log running
✓ Command runner started
● Running a test command…
```

With keys, `✓ Model API keys moved` comes before the test.

### 3.5 The result

```
High security is on.

  The agent can't change   its rules, the log
  The agent can reach      your own files, as before
  Auto mode                on, and set to ask before sensitive actions

Asking is a safety net, not a lock: the agent's commands run as you.

Turn it off any time:  xshelld setup --undo
```

The line about asking is there because a command running as the person might
answer its own prompt. The per-turn approval key is what stops that, and the
executor design accepts the remaining risk for now (§11 there, decision 1),
so the screen must not promise more. The auto mode line is shown only to
someone who uses `auto`.

For a person who is an administrator, one more line:

```
You are an administrator here. Don't type that password into
anything the agent started.
```

With keys, two lines are added:

```
  The agent can't read     your model API keys

Your API keys were readable before today. Replacing them is
optional.
```

"The agent can reach" matters as much as the line above it. Until
[contained commands](shell-sandbox.md) are enforced, an approved command can
read and change anything the person can.

### 3.6 Adding a model later

The daemon's configuration and keys belong to the service account after the
switch, so the "add a model" form cannot save them itself. The form stays the
same. Its last step runs the setup command, which asks:

```
Adding a model changes xshell's protected settings.

Administrator password: ▌
```

A model with a key has the key typed into that command too, not into the form
(§4). Switching between models that are already set up needs no password.

### 3.7 More than one person

Each person on a host is enabled once, by an administrator. The model API keys
belong to the host, so that step says what it grants:

```
Sam will be able to use this machine's models, including
OpenRouter, with its key.
```

## 4. Handling the keys

- **A key is never shown.** It is not an argument, a temporary file, a log
  line or a progress message. Setup names the provider only.
- **The moved key is tested before the switch**, by the test turn in §3.4,
  sent only to that profile's own endpoint.
- **Old copies are removed after the switch.** Setup deletes a key file that
  xshell wrote itself. It does not edit a file the person wrote, such as
  a shell profile or a `.env`, since other programs may use it. The agent
  can still read such a copy, so the result then names the file and the
  variable, without the value, in place of saying the agent can't read that key.
- **If a key has to be typed**, the prompt belongs to the privileged setup
  command, not to the `xshell` client, and does not echo. The old `xshelld`
  and what it left running are stopped by then.

## 5. Approval

High security does not mean answering more questions. Setup keeps the
person's approval choice:

- `ask` and `auto` carry over. `auto` gets the baseline `always_ask` list the
  high-security profile requires. The list itself exists (A1); the baseline
  comes with the start-up checks (E7).
- `auto-sensitive` is not accepted by the profile. Setup lowers it to `auto`
  and says so in the plan.

## 6. Failing, repairing and undoing

- **Before the switch**, any failure or `esc` removes what setup created,
  restarts the old service and says which step failed. The keys are still
  where they were, since old copies go only after the switch.
- **After the switch**, a check that fails is shown with the one thing that
  fixes it. xshell does not fall back to Standard by itself: the person would
  believe they were protected when they were not.
- **Undo** needs the administrator password, so an agent cannot do it alone.
  It keeps the audit logs, moves the model API keys back and restores the
  client's configuration, so Standard works straight away. Chats made in high
  security stay with the service account, and are there again if it is turned
  back on. Undo says so.

Each start-up check needs a message in this shape:

```
Your executor isn't running, so the agent can't run commands.
⏎ start it
```

## 7. What this needs from setup (E8)

One command, run by the welcome screen or by hand over SSH with the same
result. `xshelld setup` is a provisional name.

| Need | Why |
|---|---|
| `--plan`: list the steps and the keys to move, change nothing, need no root | §3.2 |
| `--progress json`: one line per step with an identifier, a state and, on failure, a reason and a fix. Never a credential | §3.4 |
| `--check`: run the start-up checks against a live deployment | §6 |
| `--undo` | §6 |
| A form that asks nothing, for provisioning | Hosts set up by script |
| Enables the person who ran it, and others later | §3.2, §3.7 |
| Writes the client's configuration: the service account and the daemon's socket | The client must use the new daemon, and never run turns locally |
| Adds a model, and its key | §3.6 |
| Upgrades: the same command, since an administrator owns the programs | §6 |
| Repeatable: a second run finishes an interrupted one or changes nothing | §6 |
| Takes the terminal for the password, and for a key it cannot find | §3.3, §4 |

The active profile is reported by `xshelld`. A client shows what the daemon
says and never infers it from a configuration file, which would repeat the
problem with the removed `[agent] high_security`.

**Ways around the separate accounts.** These are in the executor design (§12
there):

| | Checked by |
|---|---|
| Programs the person could replace | The daemon, each time it starts |
| Groups equivalent to root, such as `docker` | The daemon, each time it starts |
| `sudo` without a password | Setup and `--check` only. The daemon cannot see it, and it can change afterwards; the documentation says so |

Setup must not be run as root from a directory the person can write, and drops
its own cached `sudo` authorization when it finishes.

Setup cannot prove that the person's account was clean to begin with. It
starts from an account the agent has been using, and the documentation
should say so.

## 8. Decisions and open questions

Agreed in review on #238:

1. **Existing sessions:** start empty, and leave the old ones in the person's
   account, readable from Standard.
2. **Passwordless `sudo`:** setup refuses.
3. **More than one person:** the model API keys are the host's (§3.7).

Open:

1. **The folder check on macOS.** §12 of the executor design wants every
   directory above the daemon's program owned by no group a client is in.
   `/Library/Application Support` is `root:admin`, and the first account on a
   Mac is in `admin`, so a strict reading refuses it although the group cannot
   write there. Proposed: test whether a client can write, not which group
   owns it, or install under `/usr/local`, which is `root:wheel` by default.

## 9. Order of work

1. `--plan`, `--check` and the progress format, which change nothing on the
   machine and can be built against the E7 checks.
2. The screens in §3, against a stand-in that prints the same plan and
   progress. This needs only the format from step 1, so it can go on while
   the rest is built.
3. Setup and undo (E8), with the key move in §4.
4. The screens on the real command.
5. Offer the choice in §3.1 once E5, E7 and 1 to 4 pass on macOS and Linux.

Tests to have before step 5: a key setup can find, in each form in §2, is moved
without a question; no credential appears in output, logs, arguments or
progress lines; a person in `docker` or with passwordless `sudo` is stopped
before anything changes; a failure at each step returns to a working Standard setup,
and so does undo; and, from the person's account, the moved key cannot be read, and the policy,
the log and the service binaries cannot be changed.
