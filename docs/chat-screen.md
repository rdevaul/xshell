# The chat screen

The frame drawn around the REPL once the shell starts. It changes how the chat
looks, not how it works: input routes (`$`, `//`, agent text), turns, tool
approvals, interactive processes and sessions are as before. The code is
`crates/xshell-cli/src/chat.rs`.

- **Header bar**, when the chat starts: "xshell" in the brand gradient, the
  session and the working directory, and a rule under them. `//status` reports
  everything the old start-up block printed (configuration, session service,
  approval mode, audit).
- **Help hint**, for the first ten sessions: `//help for commands; //quit or
  Ctrl-D to exit`.
- **Prompt:** `› `, with the current input's `›` in the design's pink-red. A
  session that is busy is named before it (`[default agent-active] › `).
- **Model bar**, at the start and after each agent turn:

  ```text
  ● qwen3:8b  ready     38.4 tok/s   3.2s   ━━━───────── 10K/128K
  ```

  The dot is red when the last turn finished and grey when it failed; then the
  model, its status, reply tokens per second over the turn, the turn's time,
  and a gauge of how much of the context window (`context_tokens`) the last
  request filled, from the token counts the provider reported. Ollama reports
  them on its final chunk (`prompt_eval_count`, `eval_count`), which the
  Ollama adapter now reads.

Colour follows `NO_COLOR` and `TERM=dumb` (plain text), and
`XSHELL_COLOR_DEPTH`, `COLORTERM` and `TERM_PROGRAM` for 24-bit or 256
colours, as on the [welcome screen](welcome-screen.md).

## Not built yet

From the design: a bar pinned to the bottom row while the transcript scrolls
above it, the model dot turning into a small glitching galaxy while the model
works, live tokens per second during a turn, and earlier `›` markers turning
white once answered. Pinning a bar needs a scroll region that full-screen
programs run through the PTY (`vim`, `top`) must not see, so it waits for a
change to how interactive processes take over the terminal.
