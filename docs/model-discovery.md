# Model discovery

How the welcome screen finds a model server from an address, and what it reads
about a model. Everything saved comes from what the server reports, with a
comment naming the source; where a server reports nothing, nothing is written
and xshell's defaults apply. The code is in
`crates/xshell-cli/src/splash/endpoint.rs` and `probe.rs`.

## The address

What is typed or pasted is turned into the API roots to try:

- **Operation URLs are cut back.** A pasted `…/v1/chat/completions`,
  `…/api/chat`, `…/v1/models` and the like become the API root; a `/v1` or
  `/api/v1` before the operation stays.
- **A scheme is added.** `http` for loopback, private (10/8, 172.16/12,
  192.168/16), link-local and Tailscale (100.64/10) addresses, `.local` and
  `.ts.net` names and bare machine names; `https` for everything else.
- **Local addresses without a port** are tried on the ports model servers use,
  in order: 11434 (Ollama), 1234 (LM Studio), 8080 (llama.cpp), 8000 (vLLM),
  30000 (SGLang). The first that answers wins.

## The server

At each root, in order:

| Check | Server |
|---|---|
| Host `api.anthropic.com`: `GET /v1/models` | Anthropic |
| `GET /api/tags` answers with `models` | Ollama |
| `GET /api/v0/models` answers with `data` | LM Studio |
| `GET /v1/models` answers with `data`, and the host is `openrouter.ai` | OpenRouter |
| … the host is `api.openai.com` | OpenAI |
| … the entries carry `max_model_len` | vLLM (also SGLang, oMLX) |
| … `owned_by` is `llamacpp`, or `GET /props` answers | llama.cpp |
| … otherwise | another OpenAI-compatible server |

A 401 or 403 stops the search and asks for a key. Ollama is saved with
`provider = "ollama"`, Anthropic with `provider = "anthropic"`, and everything
else with `provider = "openai"` and a `base_url` ending in `/v1`.

## The model

| Server | Window in use | Longest window | Reply limit | Capabilities |
|---|---|---|---|---|
| Ollama | `/api/ps` `context_length` while loaded, else `num_ctx` in `/api/show` `parameters` | `/api/show` `model_info.<arch>.context_length` | — | `/api/show` `capabilities`: `thinking`, `tools`, `vision` |
| LM Studio | `/api/v0/models/<id>` `loaded_context_length` | `max_context_length` | — | `type: "vlm"` (vision), `capabilities: ["tool_use"]` |
| llama.cpp | `/props` `default_generation_settings.n_ctx` | — | — | `/props` `modalities.vision` |
| vLLM, SGLang, oMLX | `/v1/models` `max_model_len` | `max_model_len` | — | — |
| OpenRouter | `/models` `top_provider.context_length` | `context_length` | `top_provider.max_completion_tokens` | `supported_parameters` (`tools`, `reasoning`, `reasoning_effort`), `architecture.input_modalities` (`image`) |
| Anthropic | — | `/v1/models/<id>` `max_input_tokens` where reported | `max_tokens` where reported | — |
| OpenAI | — | — | — | — |

## What is written

- `context_tokens`: the window in use; else, for Ollama, 32768 or the model's
  longest window if smaller (Ollama's own default, often 4K, cuts most agent
  turns short, and xshell now sends this as `num_ctx`); else the longest
  window.
- `reserve_output_tokens`: the reply limit where it is under a quarter of the
  window, else an eighth of the window between 1024 and 8192.
- `max_output_tokens` (OpenAI-compatible and Anthropic profiles only): the reply
  limit.
- `vision`: as reported.
- `effort = "medium"` (OpenAI-compatible profiles only): where the endpoint
  reports that it takes `reasoning_effort`.

Before saving, the model is sent the smallest request it answers (one token of
reply) to show that it works; a model that is not loaded yet may take a while.

A server's default thinking level is read later, when the model is used, and
is shown but not saved: docs/thinking.md.

## Later: finding servers nearby

Not built yet. The plan, in order of cost:

1. **This machine:** try the ports above on localhost before anything is typed.
2. **Tailscale peers:** `tailscale status --json` lists the tailnet's machines;
   try each on the same ports, in parallel, with a short timeout.
3. **DNS-SD:** the IETF draft for `_llm-api._tcp` service discovery would let a
   server announce itself on the local network; browse for it where the
   platform offers mDNS.
