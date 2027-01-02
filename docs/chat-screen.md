# The chat screen

The screen around the REPL once the shell starts, as designed. It changes how
the chat looks, not how it works: input routes (`$`, `//`, agent text), turns,
tool approvals, interactive processes and sessions are as before. The code is
`crates/xshell-cli/src/chat.rs`.

```text
  xshell   local:standalone  ~/projects/xshell                    Unclassified
────────────────────────────────────────────────────────────────────────────────

  › what's listening on port 11434 here?
  agent requests: $ lsof -iTCP:11434 -sTCP:LISTEN
  tool result:
  ollama  4127 rich  3u  IPv4  TCP *:11434 (LISTEN)
  Ollama (pid 4127) is listening on 11434.

  $git status --short
   M crates/xshell-cli/src/main.rs

  › ▌
────────────────────────────────────────────────────────────────────────────────
  ● qwen3:8b  ready     38.4 tok/s   3.2s            ━━━───────── 10.2K/128K
```

- **Colours.** The terminal keeps its own background and text colour, so its
  theme and effects apply. `XSHELL_WELCOME_BACKGROUND=design` paints the
  design's `#0b0b0e` for the session instead (OSC 11, put back with OSC 111
  on exit).
- **Bottom rows**, pinned: two blank rows under the input; the session and
  working directory from the margin, with the classification on the right; a
  rule; then the bottom row: "xshell" in the brand gradient (white after a
  failed turn), the model, status, speed, time and context gauge. The
  transcript scrolls above them in a region that starts at the top row, so
  everything stays in the terminal's scrollback and the mouse wheel reads back
  while a reply streams (a region starting lower would drop the lines that
  scroll off it).
- **Window title**: `xshell · session · directory · model`, with `· thinking`
  or `· waiting` while a turn runs, kept current and only sent when it
  changes; the previous title is restored on exit. Useful with tabs.
- **Transcript**, scrolling between the bars. The two left columns are a
  keep-out margin: nothing is written there except the white bar that marks
  your inputs, and anything that wraps (tool lines, results, approval prompts,
  long inputs) wraps back inside the margin. Each input is shown as a white bar,
  a space, then the `›` (or a shell command's gold `$`) and the input in bold,
  with a blank line above and below, so your messages can be found by looking
  down the left edge. The input being typed has a `›` that glows through red,
  orange, pink and a touch of gold ([motion](design-guidelines.md#motion)), and
  a leading `$` turns gold in its place as it is typed. Typing `//` makes the
  `›` flare and settle to gold, since the line is for xshell. Replies are plain text in the
  terminal's own colour, with the Markdown renderer's colours removed (bold
  and italic stay), wrapped inside the margin. Tool requests, approvals and results
  sit one column further in than replies, in one grey, the command's `$` in
  gold. A blank row separates a tool request from its approval prompt, and two
  follow the answer. Approval prompts sit in the margin, with
  "Approve" and the answers (`[y/N/q]`) in the galaxy's gold (xterm 214), and
  the answer is typed inside the margin.
- **While the model works**, "xshell" on the bottom row glitches, through a
  few gold glyphs, into a box as wide as the word: a small turning galaxy and
  a flowing gradient (red to gold, with purple pixels fading in and out) that
  fade into each other every few seconds, pixels easing rather than
  switching, with now and then a gold glyph glowing up and fading. It runs
  until the reply lands; it then glitches back in 800 ms and leaves a gold echo
  of glyphs. While an approval waits for an answer, the galaxy blends (with a few gold
  glyphs) into a grey bar with a gold glow sweeping back and forth; approved,
  it blends back into the galaxy; cancelled, it glitches back to the logo,
  and the status reads `waiting`. The model name, status and time sit in fixed
  cells and never move; the model name gives way (ending in …) so the context
  gauge keeps its room. Tokens per second is averaged over the session, and the
  gauge counts the input and the streaming reply at once, replaced by the
  provider's count when it reports (Ollama reports it on its final chunk,
  `prompt_eval_count` and `eval_count`, which the Ollama adapter now reads).
- **Help hint**, for the first ten sessions: `//help for commands; //quit or
  Ctrl-D to exit`.
- `//status` reports everything the old start-up block printed (configuration,
  session service, approval mode, audit).

**When the window is resized** the terminal wraps what is on the screen anew,
bars included, so no row is where it was. Nothing is drawn while the size
keeps changing (a drag, or font zoom). Once it has held for 60 ms (280 ms
under tmux and screen, which report a new size four times a second at most)
the bottom rows, the scroll region and the line being typed or the open list
are drawn again, once, for the new size. A reply that is streaming waits
until then, five seconds at most. The transcript stays as the terminal
wrapped it, and nothing in it is lost.

The line editor (rustyline) would draw its line at once, counting rows for
the old width, which leaves a copy of the line behind. So xshell takes the
window signal from it and passes it on when the screen is ready
(`resize.rs`). A window with too few rows for the bars (fewer than eight)
gives the transcript the whole screen until it is taller.

The bottom rows are also drawn again before every prompt, so a full-screen
program run through the PTY (`vim`, `less`, `top`) that resets the scroll
region leaves the frame whole by the next prompt.

**Shell commands** (`$ls`) run with their output set in by the margins: the
command is told the terminal is four columns narrower, each line and carriage
return starts two columns in, and tabs reach the program's own stops. A
program that switches to the alternate screen (an editor, a pager, `top`)
gets the whole terminal, at its full size, until it switches back. This is
`xshell_pty::run_inset`; `run` is unchanged.

**During a turn** the input line stays live: Enter steers the turn or queues
the message, and text not sent is kept as the session's draft. `//model` and
`//think` open their list there, for the next turn ([steering](steering.md)).

**Ctrl-D** leaves xshell, with or without text on the line (unless it is
the PTY escape prefix). **Ctrl-C during a turn** cancels the turn (it stops at its next safe point)
and the prompt comes back; it no longer ends xshell with the terminal still
in the frame's colours.

**Over SSH** (`SSH_CONNECTION`, `SSH_TTY` or `SSH_CLIENT` set) the bar redraws
about seven times a second instead of 25, only when it changed, with the
cursor hidden while it visits the bar; `XSHELL_FRAME_MS` sets the interval
by hand.

`XSHELL_PLAIN_CHAT=1` leaves the terminal as it is: no frame, no background,
plain prompt. Without a terminal, or with `NO_COLOR` or `TERM=dumb`, the frame
is not drawn either.

## Not built yet

From the design: the model's
reasoning streamed in dim italic.
