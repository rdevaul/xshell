# OpenAI provider

`provider = "openai"` speaks to OpenAI's API and to the many servers that
copy it (vLLM, llama.cpp, SGLang, OpenRouter and others). A profile chooses
one of two APIs with `api`:

| `api` | Endpoint | Use it for |
|---|---|---|
| `"chat"` (the default) | `/v1/chat/completions` | Any OpenAI-compatible server, and OpenAI models that do not reason. |
| `"responses"` | `/v1/responses` | OpenAI's reasoning models. |

## Settings

| Key | APIs | Meaning |
|---|---|---|
| `api` | both | `"chat"` or `"responses"`. |
| `effort` | both | How much the model reasons. Sent as `reasoning_effort` (chat) or `reasoning.effort` (responses), only when set. xshell does not check the value beyond its form: which levels a model takes is the endpoint's to say. |
| `max_output_tokens` | both | The most tokens one reply may produce, reasoning included. See below for the field it is sent in. |
| `reasoning_summary` | responses | `"auto"`, `"concise"` or `"detailed"`: ask for a summary of the reasoning, which is what xshell shows of it. Unset, none is asked for. OpenAI gives summaries only to some organizations, and refuses the request from the others. |

The settings travel with the session's model binding (session protocol 43),
so a remote daemon speaks the API the client's profile chose. A client does
not send a binding with these settings to an older daemon, which would
ignore them and speak Chat Completions.

## Chat Completions

**The output limit.** OpenAI's reasoning models refuse `max_tokens` and take
`max_completion_tokens`. Many other servers know only `max_tokens`, and a
server that ignores a field it does not know would leave the reply unlimited
without saying so. So the limit is sent as `max_completion_tokens` only where
that field is known to be read: when the endpoint's host is `api.openai.com`,
or when the profile sets `effort`. Everywhere else it is sent as `max_tokens`.

**Reasoning is not carried between steps.** Chat Completions returns a
reasoning model's answer and tool calls, not its reasoning. In a tool loop the
model therefore starts each step without what it worked out in the one
before. Servers that return reasoning as `reasoning_content` (vLLM, SGLang,
llama.cpp, DeepSeek) are different: xshell sends that text back.

## Responses API

Each request carries the whole conversation and sets `store: false`, so
nothing is kept at OpenAI and the conversation stays where xshell keeps it.

**Reasoning.** The request asks for `reasoning.encrypted_content`. A response
from a reasoning model then holds reasoning items whose content is encrypted:
xshell cannot read them, and stores them only to send them back.

- The output items of a response (reasoning, message, tool calls) are stored
  together with the assistant message, in the order the model produced them.
  A reasoning item is only accepted back with the items that followed it.
- They are sent again as they arrived, and only to the model that wrote them.
- A message whose stored items another provider or model wrote, or whose
  stored tool calls are not the message's own, is sent as its text and tool
  calls. That loses the reasoning and nothing else.
- Compaction may drop stored items to make room, as it drops other reasoning.
  The message is then sent as its text and tool calls.
- The history budget weighs a response's encrypted reasoning by the
  reasoning tokens the provider reported for it (`output_tokens_details.
  reasoning_tokens`), at the budget's bytes per token, and not by the size of
  its base64, which can be tens of bytes per token it stands for. Counted as
  text, the reasoning filled a budget derived from `context_tokens` at a
  fraction of the window and compacted the history early and often. Items
  stored without a reported count (older sessions, or a server that reports
  none) are counted at their own size.
- A response the provider did not finish (cut off by the output limit, or
  filtered) is not stored for sending back.

**Tools** are declared with `strict: false`. Strict mode takes only schemas
whose every property is required, which xshell's tool schemas are not.

**What is refused.** As with the other providers, a tool call runs only from a
response the provider finished normally:

- A stream that ends without `response.completed` or `response.incomplete`
  is treated as interrupted, and the request may be sent again.
- A response cut off by `max_output_tokens` runs none of its tool calls; the
  model is told what happened and continues once.
- A response stopped by the content filter runs none of its tool calls.
- Anything sent after the final event fails the response.

**Tokens.** `input_tokens_details.cached_tokens` is reported as cache reads
and subtracted from input. Output includes reasoning tokens.

## Not done yet

- **Signing in with a ChatGPT subscription.** Only API keys (and credential
  commands) are supported.
- **OpenAI's hosted tools** (web search, code interpreter and the like), and
  server-side conversation state or compaction.
- **A check against the live API.** The Responses adapter is tested against
  the documented event shapes on a local server, not against OpenAI. Run a
  live turn with tool calls before relying on it.
