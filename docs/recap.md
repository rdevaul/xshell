# Recaps

Once a session has sat idle for a while, or a turn has been running that
long (five minutes by default), xshelld asks a model what it is about and
keeps the answer with the session: a few words, then a sentence.

```text
▌ Recap: Designing the xshell recap. We're working in this session to build the idle recap featur…
▌ › 
```

- **Through a long turn** the recap is pinned at the foot of the screen,
  on the first blank row above the session row, and replaced every five
  minutes while the turn runs. When the turn ends it moves into the
  transcript, under the reply.
- **In the chat** the recap appears above the line being typed, in grey with
  a grey bar in the margin, "Recap:" and its words in bold. It is one row,
  cut with … to the window. It also appears on switching to a session that
  has one, so coming back to a session says what was going on.
- **In `//sessions`** (and `//resume`, `//session`) each session shows its
  state, then its recap in full, wrapped under its column. The state is
  `current` in red for the session this xshell is in, `running` or
  `waiting` (gold) for a turn, `program` for an interactive process, and
  otherwise how long it has been idle (`idle 12m`, `idle 2h`).

## How it works

xshelld keeps each session's last activity: creating or attaching to it,
updating it, and starting or finishing a turn. A background check every
minute finds sessions due a recap:

- **idle** for `recap_after`, with more messages than at the last recap, or
- **running a turn** for `recap_after` since the turn started or since the
  last recap, whichever is later: the timer runs from the model's input
  that has not come back yet.

The request goes to the session's own endpoint (with `recap = "primary"`)
and is built to cost as little as possible: it is the session's
conversation exactly as its turns sent it, with the same system prompt,
messages and tools (`view_image` left out for a model without vision, as a
turn does), then the running turn's progress so far (the person's message,
the agent's text including what is still streaming, the tools it called),
then the recap question as a final message. A server that caches prompt
prefixes (vLLM's prefix cache, Ollama's kept context, Anthropic prompt
caching) serves the shared prefix from its cache and works only on the
tail. Neither the question nor the answer goes into the session's history,
so the session's own context window never sees them; only the short recap
is kept, on the session's record.

The request asks for no thinking (`think = "off"`, docs/thinking.md): a
two-line answer needs no reasoning. That changes only the request's thinking
switch, not the prefix. On Anthropic the session's thinking is kept, since
changing it there would invalidate the cached messages.

The answer is read as `TITLE:` (cut to five words) and `SUMMARY:`.
Reasoning written into the answer is skipped and terminal controls are
removed. If the model calls a tool instead of answering, it is asked once
more with no tools. A recap that fails is tried again only after another
wait.

The recap travels on `SessionDescriptor.recap` (session protocol 45). An
older client ignores it; an older daemon sends none. The chat follows its
own session's recap over a short second connection to the local daemon
every few seconds, and only for a session on this machine.

## Configuration

```toml
[agent]
recap = "primary"    # the session's own model (default), a profile name, or "off"
recap_after = "5m"   # at least a minute
```

xshelld reads these when it starts; restart it after changing them
(`xshelld service restart`).
