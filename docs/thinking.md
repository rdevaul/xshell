# Thinking levels

One setting says how hard the model thinks, whatever the provider:

```toml
[models.local-qwen]
provider = "ollama"
model = "qwen3:8b"
think = "high"    # "off" | "low" | "medium" | "high" | "xhigh"
```

Unset, nothing is sent for it and the model's default applies. Any other
value is refused when the file is read.

`//think` (also `//thinking`) lists the levels to choose from, with the one
in use marked. `default` comes first and says what it stands for: what the
profile sets; where it sets nothing, what the server says it uses
([below](#the-servers-default)); else the model's own way, with no level
named. `//think LEVEL` sets one, and
`//think default` goes back to the profile's; without the chat screen `//think`
prints the level and what it is sent as. Either changes it for this session
from the next turn, and both work while a turn runs. It rebuilds
the adapter, as `//model` does, but keeps the conversation. In an xshelld
session the session's model binding carries the level, so the daemon sends
it too. Editing the profile changes it for good.

## What each provider is sent

| Provider | off | low … xhigh |
|---|---|---|
| Ollama (`/api/chat`) | `think: false` | `think: true` |
| OpenAI-compatible server (vLLM, SGLang, LM Studio…) | `chat_template_kwargs: {enable_thinking: false}` | `chat_template_kwargs: {enable_thinking: true}`, `reasoning_effort: LEVEL` |
| api.openai.com, Chat Completions | nothing | `reasoning_effort: LEVEL` |
| OpenAI Responses API (`api = "responses"`) | nothing | `reasoning: {effort: LEVEL}` |
| Anthropic | no `thinking` | `thinking: {type: "adaptive"}`, `output_config: {effort: LEVEL}` |

`chat_template_kwargs.enable_thinking` is how vLLM and SGLang switch thinking
on and off for Qwen-family chat templates; a server whose template has no such
switch ignores it. Not every server takes every effort word: vLLM, for one,
may accept only `low`, `medium` and `high` as `reasoning_effort`.

A profile's own `effort` wins over the level's for the effort (`reasoning_effort`,
`reasoning.effort`, `output_config.effort`). `//think LEVEL` drops it for the
session so the level applies, and says so; on Anthropic, `//think off` keeps
it, since the effort also shapes a reply without thinking.

On Anthropic, `think` chooses the thinking, so a profile sets `think` or
`thinking`, not both. When the conversation already holds signed thinking
from earlier replies, the adapter still asks for adaptive thinking so those
blocks can be sent back (docs/anthropic-provider.md): `//think off` then turns
thinking off only for a conversation without them.

## The server's default

With no `think` or `effort` in the profile, xshell sends nothing and the
server decides. REXL3 reports what it then does, in the model's `/v1/models`
entry: `reasoning.default.level`, and `reasoning.default.thinks` (`false` is
shown as off). vLLM, SGLang, LM Studio and llama.cpp report nothing like it,
so `default` names no level there.

The level is only shown. It is never sent, so a server restarted with another
default is not held to the old one. xshell asks in the background, when the
model comes into use or waits for the next turn, at most once a minute, and
nothing waits for the answer. It asks only OpenAI-compatible servers other than
api.openai.com, and only for models of the person's own configuration. A key
goes along under the same rule as with any request (never over plain `http`
to another machine); a key from `api_key_command` does not.

## Recaps

xshelld asks for a session's two-line recap with thinking off, and otherwise
exactly as the session's turns send the conversation, so the server's prefix
cache still serves it (docs/recap.md). Anthropic is the exception: a change in
thinking settings there invalidates the cached messages, so its recap request
keeps the session's thinking.

## The welcome screen

When the server reports that a model can think, the setup writes
`think = "high"` into the new profile (docs/welcome-screen.md). Most people
run local models, which do better at high.

## Protocol

The level travels on `ModelBinding.think`, added in session protocol 48. A
client does not send a binding that sets it to an older daemon, which would
ignore it.
