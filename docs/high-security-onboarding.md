# High-security onboarding: design

**Status:** proposed. Nothing here is built. It describes what a person sees
when they turn on the high-security profile, and what that needs from setup
(stage E8 of [per-user executors](fabric-executor-design.md)). It adds no
enforcement of its own: the daemon's start-up checks (§12 there) decide
whether a deployment is high security, whatever this flow did.
**Updated:** 1 January 2027.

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
- High security is not offered until E7 and E8 work. An option that looks
  like protection and is not is worse than none.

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
  4  run a test, then switch over

Your files stay where they are, and the agent still works as you.
If a step fails, you go back to the setup you have now.

⏎ continue   esc cancel
```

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
● Running a test command…
```

With keys, `✓ Model API keys moved` comes before the test.

### 3.5 The result

```
High security is on.

  The agent can't change   its rules, the log
  The agent can reach      your own files, as before
  Auto mode                on; sensitive actions still ask

Turn it off any time:  xshelld setup --undo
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

- `ask` and `auto` carry over. `auto` keeps the always-ask rules the
  high-security profile requires.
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
  It keeps the audit logs and moves the model API keys back, so Standard works
  straight away.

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
| Repeatable: a second run finishes an interrupted one or changes nothing | §6 |
| Takes the terminal for the password, and for a key it cannot find | §3.3, §4 |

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
2. **Passwordless `sudo`:** refuse, or allow with the status showing
   "incomplete"? Proposed: refuse.
3. **More than one person on a host.** Each runs their own executor, but whose
   model API keys does the daemon use? Proposed: those of the person who ran
   setup; `adduser` then involves no keys.

## 9. Order of work

1. Agree on §2, §7 and the open questions.
2. `--plan`, `--check` and the progress format, which change nothing on the
   machine and can be built against the E7 checks.
3. Setup and undo (E8), with the key move in §4.
4. The screens in §3, on top of the welcome screen.
5. Offer the choice in §3.1 once 1 to 4 pass on macOS and Linux.

Tests to have before step 5: a key setup can find, in each form in §2, is moved
without a question; no credential appears in output, logs, arguments or
progress lines; a failure at each step returns to a working Standard setup,
and so does undo; and, from the person's account, the moved key cannot be read, and the policy,
the log and the service binaries cannot be changed.
