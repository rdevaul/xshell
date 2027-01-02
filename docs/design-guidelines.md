# Design guidelines

How xshell looks and moves, for anyone adding a screen, a prompt or a line
of output. The welcome screen (`crates/xshell-cli/src/splash/`), the chat
screen (`chat.rs`) and the audit browser (`xshell-audit/src/tui.rs`) follow
these rules. The original canvas is the claude.ai design
`N2JwCufzK62s2wcR86npv9`.

## Principles

1. **The terminal's own colours come first.** Ordinary text is drawn in the
   terminal's default foreground (SGR 39), never a fixed white, so a
   person's theme, transparency and effects still apply. Colour is for
   meaning, not decoration.
2. **One accent.** Red marks xshell and what is live; gold marks what waits
   on the person. Nothing else competes with them.
3. **Calm.** Animations are slow and soft, fade rather than switch, and
   stop meaning anything the moment they stop moving. Nothing that holds
   still may shift: bars, columns and blocks keep their place as their
   contents change.
4. **One key does the expected thing.** `⏎` accepts the default, `esc`
   backs out or skips, `ctrl-c` quits. Every screen says its keys on one
   line at the bottom.
5. **Plain words.** Say what happened and what to do next, in the second
   person, without jargon or exclamation marks. Errors name the fix.

## Colour

Every colour is given as 24-bit and as the xterm-256 fallback xshell uses
when the terminal shows fewer colours (Termius, Apple Terminal, or
`XSHELL_COLOR_DEPTH=256`). The fallback keeps the hue: a red never maps to a
grey.

| Role | 24-bit | 256 | Used for |
|---|---|---|---|
| Background | the terminal's own | — | Never painted over by default. `XSHELL_WELCOME_BACKGROUND=design` sets the design's `#0b0b0e` with OSC 11 for the session and puts the terminal's back with OSC 111 |
| Text | terminal default | — | Replies, typed input, questions being asked, key names |
| Red | `#ec2a1e` (236, 42, 30) | 160 / 197 | The `xshell` word, the model dot when it answers, the prompt `›`, ✓, `current` in pickers. Warm, toward fire, in 24-bit colour |
| Red gradient | `#fc5414` → `#e81e28` | 197 → 160 | The `xshell` word and the model name: orange-red into red |
| Fire orange | `#ff7a0c` | 208 | The mark when it first takes colour, before the red wave crosses it |
| Gold | `#ffaf00` (255, 175, 0) | 214 | What waits on the person or is for xshell: `$` commands, the `›` while a `//` command is typed, Approve, `[y/N/q]`, "did you mean //…", "name this session", waiting for xshelld, and the `›` of every question xshell asks |
| Orange | `#ff8700` | 208 | The galaxy's arms; secondary accents in the audit browser |
| Grey | `#928e89` (146, 142, 137) | 245 | Descriptions, status, tool output, key meanings |
| Dim | `#736f6b` (115, 111, 107) | 242 | The unchosen answer, faint notes |
| Rule | `#22222a` | 235 | The chat's horizontal rule |
| Error red | `#ff1e37` | 197 | "did not start", "Offline", a refused password |

Purple (`#963ce1` / 98) appears only inside the thinking animation and as
one accent in the audit browser.

Without colour (`NO_COLOR`, `TERM=dumb`, or output that is not a terminal),
everything degrades to plain text with bold for problems and reverse video
for a selection.

## Type and glyphs

| Glyph | Meaning |
|---|---|
| `●` | The model: red when it answers, grey otherwise |
| `›` | The prompt (red, or gold while a `//` command is typed), and wherever xshell asks for something: an approval, a question, the chosen item in a list or answer (gold) |
| `▌` | The input marker in the margin, and the caret in a text field |
| `✓` | Done |
| `⏎` `esc` `←→` `↑↓` `tab` `ctrl-c` | Key names in hints, always lower case |
| `·` | Separates facts on one line |
| `…` | Something under way |

Bold is for the chosen answer and for problems only. Italics are for asides
(the motto, a saved-at note).

## Layout

- **Margins.** The chat keeps a two-column margin on both sides; the input
  marker lives in the left margin. Nothing else may print there: xshell's
  own output goes through `chat::say` (every `println!` in the crate does),
  and `$` commands run with the margin as an inset, locally and through
  xshelld. Tool output and notes indent three columns.
- **Pickers** (sessions, models) open under the prompt: a gold title, rows
  with the chosen one marked by the `›`, now gold, a state column (`current` in
  red), grey details wrapped under their column, a *close* row, and the
  keys on the last row. They clear themselves once answered.
  During a turn a picker takes the input line's place instead, under a rule,
  while the transcript goes on above it.
- **Subagent rows** sit under the model bar while subagents run: `↳` under
  the model's first letter, a 2×2 square of fire colours with its own
  random pattern, the subagent's model, its state, seconds and tokens in
  the model bar's own columns (the cell rule). More than three show as
  `… N more`. A row goes the moment its answer comes back. The bar's right
  edge carries the session's tokens. Narrow windows drop the context gauge,
  then the speed, never the time or tokens.
- **Recaps** sit above the input in grey behind a grey bar, one row cut
  with …; in pickers they wrap in full ([recaps](recap.md)).
- **Centred screen, left-aligned blocks.** The welcome screen centres its
  lines, but anything that reads as a list or a form (saved chats, models,
  the setup questions) is one block: centred as a whole, its lines aligned
  left, at least 60 columns wide. A block's width never changes as it is
  answered, so it does not jump.
- **Key hints** are the last line, centred, `key meaning` pairs three
  spaces apart, the key in the terminal's colour and its meaning grey.
- **Short terminals** drop the mark first, then the version and motto;
  nothing else is cut.

## Motion

- 20 frames a second, over SSH too (`XSHELL_FRAME_MS` overrides).
  `XSHELL_REDUCED_MOTION=1` holds every animation still.
- The mark turns slowly, is black and white until the model answers, then
  takes colour: orange first, then a ragged red wave crosses it from the
  top left, and only then does the galaxy grow in. Glitches are rare and
  spread evenly.
- The cursor shows only where typing goes (the prompt, an approval, a
  question). Through a turn or while a picker is open it stays hidden, so
  redraws never flash it.
- The `›` where the person types glows: red to orange to pink, with a
  touch of gold every thirteen seconds or so, hurrying and dawdling, never
  the same way twice. It fades to gold and stays there while xshell waits on
  the person (a picker, a question, an approval) and back to red after, in
  0.9 s. Typing `//` strikes it: it flares almost white and settles to gold
  in under a second, and stays gold while the line is a command. Red is the
  model's side; gold is xshell's own commands, questions and security. The
  cursor itself is steady.
- Pixels fade between frames (eased) rather than switch.
- In the chat, the `xshell` word glitches into a six-cell pixel galaxy while
  the model thinks, and a gold scanner runs on a grey bar while an approval
  or any other question (a session's name) waits on the person. A cancel glitches back to the word.
- A step that waits (starting xshelld, sudo) shows `…` cycling once every
  1.2 s, nothing faster.

## Writing

- Lead with what happened: "xshelld did not start." Then what to do:
  "Run ./scripts/install.sh in the xshell checkout."
- Name settings exactly as they are written in the configuration
  (`[audit] enabled = true`).
- Questions are short and say what *yes* means: "Auto mode — run the
  agent's commands without asking".
- No "please", no "successfully" where "✓" says it, no exclamation marks.

## The setup

Shown once a model answers, the first time (or with `xshell setup`):

```text
● qwen3:8b  connected · gpu-box

Auto mode      run the agent's commands without asking       › yes    no
Sessions       keep chats running in xshelld, the daemon     › yes    no

            esc skip   ←→ change   ⏎ accept
```

The model's details give way to the one model line, so the questions sit
where the eye already is. Each question keeps its answer once given, and
the next appears under it.

| First question | macOS has not allowed xshelld | Done |
|---|---|---|
| ![](images/setup-1-auto.png) | ![](images/setup-2-allow.png) | ![](images/setup-3-done.png) |

A mistyped command in the chat, with the suggestion in gold:

![](images/typo-suggestion.png)
