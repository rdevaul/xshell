# High-security onboarding: design

**Status:** proposed. Nothing here is built. It describes what a person sees
when they turn on the high-security profile, and what that needs from setup
(stage E8 of [per-user executors](fabric-executor-design.md)). It adds no
enforcement of its own: the daemon's start-up checks (§12 there) decide
whether a deployment is high security, whatever this flow did.
**Updated:** 1 January 2027.

## 1. Summary

- One question, one administrator password, one checklist, one test.
- **A key the person's account could read is always replaced, never moved.**
  Setup explains why, asks for a new key, and then checks whether the old one
  still works.
- The switch happens only after the new deployment passes its test. Until
  then the person's existing setup is stopped but unchanged, and a failure
  starts it again.
- High security is not offered until E7 and E8 work. An option that looks
  like protection and is not is worse than none.

## 2. Why every old key is replaced

In a standard deployment `xshelld` and the agent's commands run as the same
person. Any command the agent ran could have read the model key, wherever it
was kept: an environment variable, a file, or the output of an
`api_key_command`. Nothing can show that none did.

Moving such a key to the service account hides the copy xshell uses. It does
nothing about a copy already taken, which keeps working until the key is
revoked at the provider. So the rule has no exception to choose:

| The credential | What setup does |
|---|---|
| The person's account could read it, now or before | Requires a new one |
| It was entered during high-security setup and only the service account has held it | Keeps it |
| The model needs no key (a local server) | Skips the step |
| Cannot tell | Treats it as readable |

"Could read", not "was read": setup does not look for evidence of a leak,
and its wording must not suggest that one happened.

An `api_key_command` needs the same care one level down. The short-lived
token it prints does not matter for long, but the credential it uses to get
one does, and that is what has to be replaced.

## 3. What the person sees

The wording below is the proposal. Names and paths are provisional.

### 3.1 The choice

```
How should xshell protect this machine?

› Standard        runs under your account, nothing to set up
  High security   the agent can't reach your model keys, its own
                  rules, or the log of what it did

High security needs your administrator password once, and a new
API key for each provider you use.
```

Standard stays the default. The need for new keys is said here, before
anything starts, because it is the part that takes the person's time.

### 3.2 The plan

Shown before the password is asked for. Nothing has changed yet.

```
This will:

  1  install xshell's services where the agent can't replace them
  2  create two accounts: one for xshelld, one for the log
  3  stop the xshell you have now, and anything it left running
  4  ask you for new API keys: OpenRouter, Anthropic
  5  run a test, then switch over

Your files stay where they are, and the agent still works as you.
If a step fails, you go back to the setup you have now.

⏎ continue   esc cancel
```

### 3.3 The keys

One screen per provider. It explains first and asks second.

```
Your OpenRouter key needs replacing                         1 of 2

Until now, commands the agent ran could read this key. We have no
sign that one did, but there is no way to be sure. Moving the key
somewhere safer wouldn't help if a copy already exists.

A new key has never been within the agent's reach. xshelld will
keep it, and your own account won't be able to read it either.

  1  Open https://openrouter.ai/settings/keys
  2  Create a new key. Leave the old one for now.
  3  Paste the new key here: ▌

⏎ check the key   esc stop and go back to Standard
```

If the same key is pasted again:

```
That's the old key. The agent could already read it, so it can't
be used here. Create a new one and paste that.
```

There is no "use it anyway". Someone who does not want to replace a key
stays on Standard, which works as before.

### 3.4 Retiring the old key

Only after the switch, so the person is never left without a working key:

```
Last step: turn off your old OpenRouter key

It still works for anyone who has a copy.

  1  Open https://openrouter.ai/settings/keys
  2  Delete the old key, the one ending in …4f2a
  3  Press ⏎ and xshell will check that it's refused

Using this key in another program? Give that program its own new
key first.

⏎ check   l later
```

Then one of:

```
✓ The old key no longer works.
```

```
The old key still works. Some providers take a few minutes.
⏎ check again   l later
```

"Later" is allowed, because another program may depend on the key. It is not
forgotten: the status shows `old OpenRouter key still active` until a check
finds it refused.

### 3.5 The checklist and the result

```
✓ Services installed
✓ Accounts created
✓ Log running
✓ New OpenRouter key works
● Running a test command…
```

```
High security is on.

  The agent can't reach   your model keys, its rules, the log
  The agent can reach     your own files, as before
  Auto mode               on; sensitive actions still ask

Turn it off any time:  xshelld setup --undo
```

The second line matters as much as the first. Until
[contained commands](shell-sandbox.md) are enforced, an approved command can
read and change anything the person can.

## 4. Handling the keys

- **Setup takes the key itself.** The prompt belongs to the privileged setup
  command, not to the `xshell` client, and does not echo. The key goes
  straight to storage only the service account can read. It is never an
  argument, an environment variable, a temporary file, a log line or a
  progress message.
- **No agent is running at the time.** The old `xshelld`, its sessions and
  the processes they left behind are stopped before the first key is asked
  for. Something running as the person could otherwise watch the terminal or
  the clipboard.
- **The clipboard is mentioned.** After a paste, setup suggests copying
  something else, since the next agent command could read it.
- **The new key is tested before it is accepted**, with the cheapest
  authenticated request the provider has, sent only to that profile's own
  endpoint.
- **The old key is compared and checked without being shown.** Setup holds it
  in memory, prints at most its last four characters, and sends it only to
  the endpoint it was already used with. A refusal (401) is the only proof
  that it is off; a timeout or any other error proves nothing. Keeping it to
  check later is an open question (§8).
- **Old copies are removed after the switch.** Setup deletes a key file that
  xshell wrote itself. It does not edit a shell profile or a `.env` the
  person wrote; it names the file and the variable, without the value.

## 5. Approval

High security does not mean answering more questions. Setup keeps the
person's approval choice:

- `ask` and `auto` carry over. `auto` keeps the always-ask rules the
  high-security profile requires.
- `auto-sensitive` is not accepted by the profile. Setup lowers it to `auto`
  and says so in the plan.

## 6. Failing, repairing and undoing

- **Before the switch**, any failure or `esc` removes what setup created,
  restarts the old service and says which step failed. If a new key was
  entered by then, setup says it was discarded and can be deleted at the
  provider.
- **After the switch**, a check that fails is shown with the one thing that
  fixes it. xshell does not fall back to Standard by itself: the person would
  believe they were protected when they were not.
- **Undo** needs the administrator password, so an agent cannot do it alone.
  It keeps the audit logs. It does not copy keys back to the person's
  account: Standard asks for a key again, and turning high security on later
  replaces that one too.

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
| `--plan`: list the steps and the keys to replace, change nothing, need no root | §3.2 |
| `--progress json`: one line per step with an identifier, a state and, on failure, a reason and a fix. Never a credential | §3.5 |
| `--check`: run the start-up checks against a live deployment | §6 |
| `--undo` | §6 |
| Repeatable: a second run finishes an interrupted one or changes nothing | §6 |
| Takes the terminal for the key prompts | §4 |

The active profile is reported by `xshelld`. A client shows what the daemon
says and never infers it from a configuration file, which would repeat the
problem with the removed `[agent] high_security`.

**Checks to consider adding to the profile.** Writing the flow turned up
three ways the person's account could still reach the service account. The
start-up checks in the executor design do not list them:

1. **Programs the person can replace.** If the service runs an `xshelld`
   from a directory the person can write, such as `~/.local/bin`, an agent
   command can replace it and get the keys at the next restart. The
   binaries, their directories, the service definitions and the
   configuration need an owner other than any client account. Setup itself
   must not be run as root from such a directory either.
2. **Passwordless administrator rights.** If the person can use `sudo`
   without a password, so can the agent, and the accounts separate nothing.
   Setup should detect this and stop with an explanation. It should also
   drop its own cached `sudo` authorization when it finishes.
3. **Groups equivalent to root**, such as `docker` on Linux. Same problem,
   same treatment.

Setup cannot prove that the person's account was clean to begin with. It
starts from an account the agent has been using, and the documentation
should say so.

## 8. Open questions

1. **Existing sessions.** The agent could have changed their history, and it
   may contain secrets. Proposed: start empty and leave the old sessions in
   the person's account, readable from Standard. The alternative is an
   explicit import that marks them as older than the switch.
2. **Checking the old key later.** "Later" in §3.4 needs the old key again.
   Proposed: the service account keeps it until it is refused, then deletes
   it. The alternative is to ask the person to confirm, which proves less.
3. **Providers without a cheap authenticated request.** Is a minimal model
   call, which costs a little, acceptable with a notice?
4. **Passwordless `sudo`:** refuse, or allow with the status showing
   "incomplete"? Proposed: refuse.
5. **More than one person on a host.** Each runs their own executor, but who
   enters the shared model keys? Proposed: the administrator, once;
   `adduser` then involves no keys.

## 9. Order of work

1. Agree on §2, §7 and the open questions.
2. `--plan`, `--check` and the progress format, which change nothing on the
   machine and can be built against the E7 checks.
3. Setup and undo (E8), with the key replacement in §4.
4. The screens in §3, on top of the welcome screen.
5. Offer the choice in §3.1 once 1 to 4 pass on macOS and Linux.

Tests to have before step 5: an old key is refused when pasted again; no
credential appears in output, logs, arguments or progress lines; a failure at
each step returns to a working Standard setup; and, from the person's
account, the new key cannot be read, and the policy, the log and the service
binaries cannot be changed.
