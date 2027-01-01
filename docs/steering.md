# Steering and queued messages

While an agent turn runs, the input line stays live. What the person types
there is not lost to the turn: Enter either hands the message to the running
turn (steering) or keeps it for the next turn (queueing). Issue #219.

```toml
[agent]
during_turn = "steer"   # the default: steer when the model can take it, else queue
# during_turn = "queue" # always wait for the turn to end
```

## Steering

A steered message reaches the model at the turn's next step: after the
current model response, or after the tool calls it asked for have run, and
before the next model request. It is added to the conversation as a user
message, so the agent changes course without the turn restarting. If the
model has just given its answer, the turn goes on with the message instead
of ending.

The message shows above the input line in grey, `steering…`, until the turn
takes it. Then it joins the transcript as an input line (`▌ › …`), at the
point the model saw it, and it is in the history and the audit trail like any
input: an `input` record with route `steer`, written by whichever process runs
the turn.

Only the root agent is steered. A subagent's turn runs on; its parent sees
the message at its own next step.

## Queueing

A queued message shows above the input line as `queued`, and is sent as the
next turn as soon as the running one completes. Several queued messages go
together, one turn. Any other `//command`, or a `$ command`, typed during a
turn is always queued, and runs on its own when the turn ends: it is for
xshell, not for the model.

If the turn is cancelled or fails, nothing is sent on the person's behalf:
queued messages, and any steering message the turn never took, come back in
the input line as a draft.

## The model and its thinking

`//model` (or `//models`) and `//think` (or `//thinking`) work during a turn.
Their list opens in the input line's place, under a rule like the one above
the model bar, and the reply streams on above it: `↑` `↓` choose, `⏎`
selects, `esc` closes the list without stopping the turn. The model at work
is left alone. The choice shows above the input line as `next turn` and
applies as soon as the turn ends, before any queued message; choosing again
replaces it, and choosing the one in use takes it back. A model applies
before its thinking level, since a profile brings its own level; while a
model waits, `//think` lists the levels for that model, its own marked
`next turn` until another is chosen.
`//model NAME` and `//think LEVEL` typed out do the same.

Unlike a queued message, a change of model or thinking stands when the turn
is cancelled or fails, and when the person leaves for another session: it
applies the next time its own session is between turns. An approval closes an
open list, and a list still open when the turn ends opens again at the prompt.

## When steering is not possible

Steering falls back to the queue, with one note in the margin for the turn,
when:

- the model does not take a user message in the middle of a turn
  (`AgentAdapter::supports_steering`). Every built-in provider does: each
  request carries the whole history, a user message after tool results is a
  valid request for all of them (the Anthropic adapter puts it in the message
  that holds the results, after them, as its API requires), and the message is
  only appended, so an append-only history with signed reasoning stays valid.
  An adapter whose provider requires the assistant to speak next after a tool
  result would return false;
- the session host is older than session protocol 46, which added steering;
- the client did not start the turn (a turn reattached to from another
  xshell): steering takes the turn's approval key, as approving a call does;
- the turn ended before the message arrived. Such a message is sent as the
  next turn, like a queued one.

## The input line

- Enter sends the line (steer or queue, as above).
- Up arrow, on an empty line, takes the newest queued message back for
  editing; it leaves the queue until it is sent again. A steering message has
  already gone to the turn and cannot be taken back. Up again walks the input
  history, as at the prompt; down comes back.
- Backspace, Ctrl-U (clear the line) and Ctrl-W (delete a word) edit; the
  line is edited at its end.
- Ctrl-C cancels the turn, as before. In a daemon turn the controller escape
  (Ctrl-] by default) works as before.

The input line sits where the prompt sits between turns, so it does not move
when a turn starts. A waiting message takes the row above it, and a recap
pinned during a long turn (docs/recap.md) the row above that; the rows grow
upward, and the transcript moves up out of their way. Sending a message moves
a pinned recap into the transcript. The terminal's own cursor stays with the
transcript, which is still being written; the input line draws its own block.

## Drafts

Text typed and not sent is the session's draft: it is kept per session (by
the session's id, or `local` without a session host), in memory and in
xshell's state directory (`drafts/`, files readable by their owner only), so
it is there after switching sessions and coming back, and after restarting
xshell. It comes back in the input line, at the prompt or during the next
turn. Sending a message clears it; so does Ctrl-C at the prompt. A
`//command` leaves it, so a person can type `//switch other` over a draft and
find the draft again on return.

## How it works

- `xshell_execution::TurnObserver::take_steering` is asked for messages before
  each of the root agent's provider requests, and once more when the agent
  gives its answer. The engine appends each as a user message and emits
  `ExecutionEvent::Steered { message }`.
- Without xshelld, `LocalObserver` takes them from the input thread
  (`live::LocalLive`), which reads the terminal in raw mode while the engine
  runs and lets go of it while an approval prompt reads a line.
- With xshelld, `follow_daemon_turn` feeds the keys it already reads to the
  input line, and sends a message with `ClientRequest::Steer { session_id,
  turn_id, message, approval_key }` (protocol 46). The daemon holds it on the
  active turn until the engine takes it; it refuses one for a turn that is not
  active, a wrong key, or a model that does not take steering.
