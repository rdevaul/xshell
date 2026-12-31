# The welcome screen

When xshell starts with a terminal on both standard input and output, it opens
a welcome screen before the shell. The screen shows the mark, the model xshell
will use and whether it answers, and offers a one-screen way to add a model.
It replaces copying `config.example.toml` and exporting key variables as the
way to get a first model working.

The code is in `crates/xshell-cli/src/splash/`.

## States

1. **Unconnected:** no model profile. `esc` starts the shell anyway; `⏎` opens
   *Add model*.
2. **Connected:** the profile to use is the one `--profile` names, else
   `default_model`, else the only profile there is. Its server is checked on
   every launch:

   ```text
   ● qwen3:8b
   Online · 18 ms · 40K context of 128K · thinking · tools · gpu-box (Ollama)
   http://100.101.7.3:11434
   ```

   The dot is the chat's: red when the model answers, grey while checking or
   when it does not.

   The window shown first is the one xshell will use (`context_tokens`, else
   what the server runs the model with); the second is the most the model
   takes. The mark stays black and white until the server answers, and only
   then takes colour; it goes back to black and white if the server stops
   answering. `⏎` or `esc` start a new chat, `r` resumes a saved one, `c`
   checks the server again, `m` lists the model profiles saved in the
   configuration (⏎ makes the chosen one the default and checks it), `a` adds
   a model, `ctrl-c` quits xshell.
3. **Resume:** with the session service running (`session_fabric.enabled`
   and `xshelld`), `r` lists its saved chats, newest first, with their model,
   working directory and when they were last used. `↑` `↓` choose, `⏎`
   resumes, `esc` goes back. With saved chats, `⏎` on the welcome screen
   starts a new chat (`chat-1`, `chat-2`, …) rather than the service's default
   session. Without the service there are no saved chats and `r` is not
   offered.
4. **Add model:** endpoint, model and key on one screen. As it opens, it
   looks for model servers on this machine: Ollama (11434), LM Studio (1234),
   llama.cpp (8080), vLLM (8000), SGLang (30000), and any OpenAI-compatible
   runner on 8001, 8002, 8081, 8888, 5000, 5001, 7860, 9000 or 4000. The first
   one found fills in the endpoint and model, and its models are listed under
   the model to choose with `↑` `↓`; `tab` on *Endpoint* goes through the
   other servers found. When none answers, it says so and the address is
   typed instead.
   - `⏎` on *Endpoint* looks for a server there (see
     [model discovery](model-discovery.md)) and fills in its first model.
   - `tab` and `shift-tab` on *Model* go through the models the server lists;
     any other name can be typed.
   - `⏎` on *API key* reads what the server reports about the model, sends it
     the smallest request it answers, saves the profile, makes it the default,
     and returns to *Connected* with "Model successfully loaded".
   - `↑` `↓` move between fields, `ctrl-u` clears one, `esc` goes back.

5. **Setup:** once the model answers, the first time xshell runs (the
   configuration has no `[agent] approval` yet), after a model is added, or
   with `xshell setup`. The model's details give way to one line, the red
   dot and the model, left-aligned with three questions asked one at a time,
   each answered with `⏎` for its default (`←→`, `y` or `n` change it):

   | Question | Default | Writes |
   |---|---|---|
   | Auto mode: run the agent's commands without asking | yes | `[agent] approval = "auto"` |
   | High security: ask before every command, even in auto | no | `[agent] high_security`, and `approval = "ask"` when on |
   | Sessions: keep chats running in xshelld, the daemon | yes | `[session_fabric] enabled`, `required = false`, `max_approval` |

   Every answer also writes `[agent] guide = true`, which adds xshell's
   built-in guide for the agent (`crates/xshell-cli/skills/xshell/SKILL.md`)
   to the system prompt.

   With sessions on, xshell runs `xshelld service install` with this
   configuration (a launchd agent on macOS, a `systemd --user` unit on
   Linux) and waits for the daemon to answer on its socket. On macOS, if the
   agent is not allowed to run in the background, it says so: `⏎` opens
   System Settings › Login Items, and xshell carries on by itself once the
   daemon answers, starting it again every few seconds while it waits. On
   Linux, if systemd would stop the daemon at logout, it asks for the sudo
   password once to run `loginctl enable-linger`; the password goes to
   `sudo -S -k` on standard input and is kept nowhere. `esc` at any step goes
   on without sessions; `//new` still starts a fresh chat in place. A final
   line confirms what is set, and `⏎` starts the chat.

   `xshelld` comes from `./scripts/install.sh`, which installs it beside
   `xshell`. Without it the step says so and offers to go on without
   sessions.

The welcome screen is skipped when `--provider`, `--model` or `--base-url`
already says which model to use, when either end is not a terminal, and when a
subcommand runs (`xshell run` and the others).

## What is saved

The profile goes in the configuration file (`--config`, `XSHELL_CONFIG`, or
`~/.config/xshell/config.toml`), appended under a comment; the rest of the file
is kept as it is. `default_model` is set to it. Each value read from the server
has a comment saying where it came from:

```toml
# Added by the xshell welcome screen: Ollama at http://100.101.7.3:11434.
[models.gpu-box]
provider = "ollama"
model = "qwen3:8b"
base_url = "http://100.101.7.3:11434"
# The window the server runs the model with, from Ollama /api/ps (the model takes up to 131072).
context_tokens = 40960
# An eighth of the window, held back for the reply.
reserve_output_tokens = 5120
# Images, from Ollama /api/show capabilities.
vision = false
# The model can think, from Ollama /api/show capabilities. //think changes it per session.
think = "high"
```

When the server reports that the model can think (Ollama's `thinking`
capability, or OpenRouter's `reasoning` parameters), the profile gets
`think = "high"`: most people run local models, which do better thinking
hard. That level also sets the reasoning effort, so no `effort` is written
beside it. `//think LEVEL` changes it for a session, and editing the line
changes it for good (docs/thinking.md). Profiles saved before are left alone.

The profile is named after the machine (`gpu-box`), or after the server when it
runs on this machine (`ollama`, `lmstudio`) or is a known service
(`openrouter`, `openai`, `anthropic`). A taken name gets `-2`, `-3`, … Saving a
model that already has a profile only makes that profile the default.

A key is written to `~/.config/xshell/keys/<profile>.key` with mode 0600 and
read through `api_key_command`; it is never written to the configuration file.
The new file is checked by loading it as xshell will before it replaces the old
one.

## The mark

A chancery-italic lowercase x, after the first italic type (Venice, about
1500): a heavy stroke that swells and tapers to an entry hook and exit flick,
and a hairline with ball terminals. It is drawn in half-block pixels (28 × 24,
so 28 columns by 12 rows), turns once every 14 seconds, and is 4 × 4
ordered-dithered into seven levels per channel with faint scanlines. Static
flickers around it, denser while it is grey, with a glitch burst every 2–5
seconds.

When the model answers, colour takes over behind a ragged, red/blue-split edge
that pans across in 1.6 seconds, and pans back out if the model stops
answering. The palette loops red → hot red (xterm 197) → crimson (161) → orange (208), drifting once every
24 seconds. The letter casts a two-step drop shadow down and to the left, darkening the
stars behind it toward a deep gold (bare sky is left alone), with a few
rainbow pixels flickering at its edge over the stars once coloured. A golden spiral galaxy after Andromeda (M31) grows in behind the
mark from the core outward, in true 3D: a thin disc of stars on two tightly
wound arms tilted 65° from face-on, a fat bulge, a dust lane on the near side,
and the companions M32 and M110. It turns once every two minutes.

The screen draws at 20 frames a second and writes only the cells that changed:
under 1% of one core and about 50 KB/s to the terminal at 120×40 (release
build, measured), and 5 MB resident. The chat screen draws nothing at an idle
prompt. It redraws whole after a resize and draws at
any size down to 1 × 1, dropping the mark, then the version lines, when the
terminal is too short.

## Colour

The screen looks the same in every terminal theme:

- **No theme colours.** Colours are written as 24-bit SGR or as entries 16–255
  of the 256-colour table, never as the 16 colours a theme may remap. A test
  enforces it.
- **The terminal's background.** It draws on the terminal's own background,
  as the person set it. `XSHELL_WELCOME_BACKGROUND=design` paints the
  design's near-black instead, for a light theme the colours would wash out
  on.
- **Depth**, decided in this order:
  1. `XSHELL_COLOR_DEPTH=truecolor|256|none`;
  2. `NO_COLOR` (none), `TERM=dumb` (none);
  3. the environment: `COLORTERM=truecolor|24bit`, a `TERM` such as
     `xterm-ghostty`, `xterm-kitty` or `*-direct`, `TERM_PROGRAM` (iTerm2,
     WezTerm, Ghostty, VS Code and others; Apple Terminal gets 256),
     `VTE_VERSION` ≥ 3600 (GNOME Terminal, Ptyxis), `KITTY_WINDOW_ID`,
     `WT_SESSION`;
  4. the few terminals that show only 256 colours: the Linux console, GNU
     screen, and Terminal.app before macOS 26;
  5. otherwise 24-bit, since nearly every terminal in use shows it, whether or
     not it says so (over SSH, `COLORTERM` is not passed on).
- **256 colours** (Termius, Apple Terminal): brand colours map to hand-picked
  entries (red 203, hot red 197, crimson 161, orange 208, gold 214), greys to the 232–255
  ramp, and the rest to the nearest cube colour.
- **Theme.** The same query reads the terminal's background colour (OSC 11),
  for the chat screen to tell light themes from dark.

## Settings

| Variable | Effect |
|---|---|
| `XSHELL_NO_WELCOME=1` | Skip the welcome screen. `xshell setup` still opens it. |
| `XSHELL_REDUCED_MOTION=1` | A still mark and galaxy, no static or glitches. |
| `XSHELL_COLOR_DEPTH` | `truecolor`, `256` or `none`, over what is detected. |
| `XSHELL_WELCOME_BACKGROUND=design` | Paint the design's near-black background instead of keeping the terminal's. |

## In the chat

The first ten sessions print `xshell — //help for commands; //quit or Ctrl-D to
exit` at the top of the chat, then stop. The count is kept in
`help-hint-count` in xshell's state directory (`$XDG_STATE_HOME/xshell`, else
`~/Library/Application Support/xshell` on macOS and `~/.local/state/xshell`
elsewhere); delete it to see the hint again.

A mistyped control command is caught before it runs: `//sesions` offers
`//sessions`, `⏎` runs it with the arguments as typed and `esc` drops the
line. The nearest command within two edits (one for names of three letters
or fewer), or the only command the name begins, is offered; nothing is
offered when two are equally close.

`//audit` opens the audit browser (`xshell-audit tui`) in the chat's
colours, on a session when one is named; `//audit status` reports the audit
connection as before. With auditing off it says so instead.

`//audit on` turns auditing on for this user: it writes `[audit]`
(`enabled` and `required`, the socket and a private log directory under
xshell's state directory), installs `xshell-auditd` as a launchd agent or
`systemd --user` unit, waits for it to answer, and starts recording in this
xshell at once. With sessions on it offers to restart xshelld (which reads
the configuration when it starts) and start xshell again, so session
activity is recorded too. This is the same-user deployment of
[auditing](auditing.md): it shows accidents and changes from other
accounts, not changes made as this user; the protected deployment is set
up by hand. `//audit off` does not turn it off: an agent could type it. It
names the configuration line to change instead.

Colours, glyphs, layout and motion for all of these are in
[design guidelines](design-guidelines.md).

Sessions have names. The first is `default`. `//new` with no name starts
`chat-1` (the first free number) and asks, in gold with the waiting scanner
on the bottom row, for a better one: what is typed becomes the name (spaces
turn into `-`), and `⏎` on nothing keeps `chat-1`. `//name NAME` renames the
current session at any time, and `//name` alone asks. Renaming needs an
xshelld that speaks session protocol 44; after upgrading, run
`xshelld service restart`.

`//sessions` (also `//session` and `//resume`) opens the session picker
under the prompt: every session on the connected hosts with what it is
doing, its model and host, the current one marked *here*, and *+ new
session* at the end. `↑` `↓` (or `k` `j`) choose, `⏎` opens (the current
one picks up a turn or program left running in it), `esc` closes. It is in
gold with the waiting scanner, like every question. `//resume NAME` switches
straight to a session.

`//model` (also `//models` and `//model list`) opens the model picker the
same way: the model in use first, marked *current*, the other profiles under
it, and *+ add a model* one `↑` above it. That (or `//model add`) opens this
screen's form alone: no setup questions follow, `esc` goes back to the chat,
and the chat switches to the model it saves. The default model stays as it
was. xshelld reads the commands that give it keys when it starts, so a model
with an API key needs `xshelld service restart` before a session it hosts can
switch to it; xshell says so. During a turn the pickers open above the bars
([steering](steering.md#the-model-and-its-thinking)).

Everything xshell prints itself, `//` commands included, keeps the chat's
left margin: `println!` and `eprintln!` in `xshell-cli` go through
`chat::say`, which sets each line in while the chat screen is drawn. `$`
commands keep it too, whether they run here or in xshelld.
