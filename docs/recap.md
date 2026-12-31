# Recaps

Once a session has sat idle for a while (ten minutes by default), xshelld
asks a model what it is about and keeps the answer with the session: a few
words, then a sentence.

```text
▌ Recap: Designing the xshell recap. We're working in this session to build the idle recap featur…
▌ › 
```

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
minute finds sessions idle for at least `recap_after`, with something said
in them and more messages than at their last recap, and with no turn or
program running. For each it sends the conversation's latest text (no tool
output, at most 12,000 characters) to the recap model with a short
instruction, and reads back `TITLE:` (cut to five words) and `SUMMARY:`.
Reasoning the model writes into its answer is skipped, and terminal
controls are removed. A recap that fails is tried again only after another
idle period.

The recap travels on `SessionDescriptor.recap` (session protocol 45). An
older client ignores it; an older daemon sends none. The chat follows its
own session's recap over a short second connection to the local daemon
every few seconds, and only for a session on this machine.

## Configuration

```toml
[agent]
recap = "primary"    # the session's own model (default), a profile name, or "off"
recap_after = "10m"  # at least a minute
```

xshelld reads these when it starts; restart it after changing them
(`xshelld service restart`).
