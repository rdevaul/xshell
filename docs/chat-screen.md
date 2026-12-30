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

- **Colours.** The terminal takes the design's background (`#0b0b0e`) for the
  session, set with OSC 11 and put back (OSC 111) on exit;
  `XSHELL_WELCOME_BACKGROUND=terminal` keeps the terminal's own. Text keeps the
  terminal's own colour, so its theme and effects apply.
- **Header bar**, on the top two rows: "xshell" in the brand gradient, the
  session and working directory, the classification on the right, and a rule.
- **Transcript**, scrolling between the bars, set in two columns. Inputs are
  bold in the terminal's own colour; the input being typed has a hot-red `›`.
  Once a line starts with `$`, a gold `$` takes the place of the `›`, as it is
  typed and in the transcript. Replies are faint in the terminal's own colour,
  with the Markdown renderer's colours removed (its bold and italic stay), and
  wrap two columns narrower. Tool requests are dim with the command's `$` in
  gold; tool results grey. Approval prompts sit in the margin, with
  "Approve" and the answers (`[y/N/q]`) in the same gold as `$`.
- **Model bar**, on the bottom two rows: a rule, then the model dot, directly
  under the prompt's `›` (red when ready, grey after a failed turn). When a
  turn starts the dot slides right and becomes a square, and a small galaxy
  in colour pixels spirals out of it, four cells wide, with a few dim glyphs
  at its front; it turns while the model works, folds back the same way in
  800 ms when the reply lands, and leaves a gold echo of glyphs that fades
  quickly. The model, status and time sit in fixed cells and
  never move. Then the model, its status, reply tokens per second over the last turn,
  the turn's time (counting while it runs), and a gauge of how much of the
  context window (`context_tokens`) the last request filled, from the token
  counts the provider reported. Ollama reports them on its final chunk
  (`prompt_eval_count`, `eval_count`), which the Ollama adapter now reads.
- **Help hint**, for the first ten sessions: `//help for commands; //quit or
  Ctrl-D to exit`.
- `//status` reports everything the old start-up block printed (configuration,
  session service, approval mode, audit).

The bars are drawn again before every prompt, so a resize, or a full-screen
program run through the PTY (`vim`, `less`, `top`) that resets the scroll
region, leaves the frame whole by the next prompt.

`XSHELL_PLAIN_CHAT=1` leaves the terminal as it is: no frame, no background,
plain prompt. Without a terminal, or with `NO_COLOR` or `TERM=dumb`, the frame
is not drawn either.

## Not built yet

From the design: live tokens per second during a turn, and the model's
reasoning streamed in dim italic.
