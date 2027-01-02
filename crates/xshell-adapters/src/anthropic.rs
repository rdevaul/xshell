//! The Anthropic Messages API (`POST /v1/messages`), streamed.
//!
//! See `docs/anthropic-provider.md`. Built: request mapping, streaming,
//! `stop_reason` mapping, images, both credential headers, the API version,
//! effort and thinking settings, retry with backoff (P1); replay of signed
//! thinking blocks (P2); usage (P3); cache breakpoints (P5); and server-side
//! compaction at a token threshold (the adapter part of P6). Credential
//! commands (P4) and the engine's append-only history mode (the rest of P6)
//! come later.

use crate::credential::Credentials;
use crate::images::{Laid, lay_out};
use crate::{AgentAdapter, CredentialRefreshed, CredentialSource, FailedResponse, stream_lines};
use async_trait::async_trait;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use xshell_core::{
    AdapterError, AgentDescriptor, AgentEvent, AnthropicSettings, AssistantResponse, ChatMessage,
    ChatRequest, MessageRole, ProviderBlocks, ProviderCompaction, TokenUsage, ToolCall,
};

/// The provider name stored with replayable blocks.
const PROVIDER: &str = "anthropic";
/// `anthropic-version` sent when the profile names none.
pub const DEFAULT_API_VERSION: &str = "2023-06-01";
/// `max_tokens` sent when the profile names none. Streaming makes large
/// values safe.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 32_000;
/// Text sent in place of a tool result with no output; the API refuses an
/// empty text block.
const EMPTY_TOOL_RESULT: &str = "(no output)";
/// Text of the result supplied for a `tool_use` whose result is missing from
/// the history, so the request still pairs every call with a result.
const INTERRUPTED_TOOL_RESULT: &str = "(this tool call was interrupted and produced no result)";
/// Longest tool id the API accepts.
const MAX_TOOL_ID_LEN: usize = 64;

/// Retries of a request the API answered with an overload, rate-limit or
/// server error status.
const MAX_STATUS_RETRIES: u32 = 6;
const RETRY_BASE: Duration = Duration::from_secs(1);
const RETRY_CAP: Duration = Duration::from_secs(30);
const RATE_LIMIT_RETRY_CAP: Duration = Duration::from_secs(60);
/// Total time spent waiting between retries of one request.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);

/// The beta header and context edit for compaction at a token threshold.
const COMPACT_BETA: &str = "compact-2026-01-12";

/// The beta header that lets a request say what to do with a replayed
/// thinking block whose conversation has changed.
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const COMPACT_EDIT: &str = "compact_20260112";
/// The API's default trigger, and the smallest it accepts.
pub const DEFAULT_COMPACT_AT_TOKENS: u64 = 150_000;
const MIN_COMPACT_AT_TOKENS: u64 = 50_000;
/// The summarization prompt sent after the API's default prompt produced no
/// summary. With tools defined, the model sometimes calls one instead of
/// summarizing; the API then returns an empty `compaction` block and
/// compacts nothing. This prompt rules tools out, at a cost: on some models
/// a custom prompt summarizes without the earlier thinking.
const NO_TOOLS_SUMMARY_PROMPT: &str = "Summarize the transcript inside <summary></summary> tags. \
Include everything needed to continue the task in the next context window: the task, the state of \
the work and of the files, decisions and why they were made, what failed, and the next steps. Do \
not call any tools while writing this summary; respond with text only.";

/// Which header carries the credential.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnthropicAuth {
    /// `x-api-key`, as the API itself expects.
    #[default]
    ApiKey,
    /// `Authorization: Bearer`, as most gateways issuing short-lived tokens
    /// expect.
    Bearer,
}

/// What the profile sets beyond the model and endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicOptions {
    pub auth: AnthropicAuth,
    pub api_version: String,
    pub max_output_tokens: u32,
    /// `output_config.effort`. Sent whenever set: the default differs by
    /// model, and comparisons depend on it.
    pub effort: Option<String>,
    /// `thinking: {type: "adaptive", display}` when set, with the display
    /// ("omitted", "summarized"); thinking is not requested when `None`.
    pub thinking_display: Option<String>,
    /// Extra `anthropic-beta` values.
    pub betas: Vec<String>,
    /// Whether to send `anthropic-beta` at all. Some gateways reject it.
    pub send_betas: bool,
    /// The lifetime of the prompt-cache entries the request asks for, or
    /// `None` to ask for none.
    pub cache_ttl: Option<CacheTtl>,
    /// Compaction on the server when the prompt reaches a size, or `None`.
    pub compaction: Option<Compaction>,
    /// Whether xshell must leave sent messages as they are (see
    /// [`AgentAdapter::append_only_history`]). On unless the profile sets
    /// `history = "editable"`.
    pub append_only: bool,
}

/// Server-side compaction (`compact_20260112`): when a request's input
/// reaches `at_tokens`, the API summarizes the conversation, returns the
/// summary as a `compaction` block at the head of the response, and
/// continues from it. The block is replayed like any other; the API ignores
/// everything before it. The history is only appended to, so signed thinking
/// stays valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compaction {
    pub at_tokens: u64,
    /// Replaces the API's summarization prompt.
    pub instructions: Option<String>,
}

/// How long a prompt-cache entry lives after its last use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheTtl {
    /// The API's default. Requests in a tool loop arrive well within it.
    FiveMinutes,
    /// Survives longer pauses, such as a slow tool, at twice the write
    /// price.
    OneHour,
    /// Five minutes until a pause between two requests of a turn reaches
    /// [`LONG_PAUSE`], then one hour for the rest of the turn: a turn that
    /// ran one slow tool is likely to run another.
    Auto,
}

/// The pause between two requests of a turn from which
/// [`CacheTtl::Auto`] asks for the one-hour lifetime. It is under five
/// minutes because a pause this long says the next may outlast the entry.
pub const LONG_PAUSE: Duration = Duration::from_secs(4 * 60);

impl CacheTtl {
    /// The lifetime to ask for, given whether the turn has had a long pause.
    fn resolved(self, long_pause: bool) -> Self {
        match self {
            Self::Auto if long_pause => Self::OneHour,
            Self::Auto => Self::FiveMinutes,
            fixed => fixed,
        }
    }

    fn marker(self) -> Value {
        match self {
            Self::FiveMinutes | Self::Auto => json!({"type": "ephemeral"}),
            Self::OneHour => json!({"type": "ephemeral", "ttl": "1h"}),
        }
    }
}

/// Effort levels the API accepts.
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const THINKING_DISPLAYS: &[&str] = &["omitted", "summarized"];

impl AnthropicOptions {
    /// Options from a profile's settings, or why they are not valid.
    pub fn from_settings(settings: &AnthropicSettings) -> Result<Self, String> {
        let defaults = Self::default();
        let auth = match settings.auth.as_deref() {
            None | Some("x-api-key") => AnthropicAuth::ApiKey,
            Some("bearer") => AnthropicAuth::Bearer,
            Some(other) => {
                return Err(format!("auth {other:?} is not \"x-api-key\" or \"bearer\""));
            }
        };
        if let Some(effort) = settings.effort.as_deref()
            && !EFFORTS.contains(&effort)
        {
            return Err(format!(
                "effort {effort:?} is not one of {}",
                EFFORTS.join(", ")
            ));
        }
        let thinking_display = match settings.thinking.as_deref() {
            None | Some("omit") => {
                if settings.thinking_display.is_some() {
                    return Err("thinking_display needs thinking = \"adaptive\"".into());
                }
                None
            }
            Some("adaptive") => {
                let display = settings.thinking_display.as_deref().unwrap_or("omitted");
                if !THINKING_DISPLAYS.contains(&display) {
                    return Err(format!(
                        "thinking_display {display:?} is not one of {}",
                        THINKING_DISPLAYS.join(", ")
                    ));
                }
                Some(display.to_owned())
            }
            Some(other) => {
                return Err(format!(
                    "thinking {other:?} is not \"adaptive\" or \"omit\"; the current models \
reject \"disabled\" and budget_tokens"
                ));
            }
        };
        let cache_ttl = match settings.cache_ttl.as_deref() {
            None | Some("5m") => Some(CacheTtl::FiveMinutes),
            Some("1h") => Some(CacheTtl::OneHour),
            Some("auto") => Some(CacheTtl::Auto),
            Some("off") => None,
            Some(other) => {
                return Err(format!(
                    "cache_ttl {other:?} is not \"5m\", \"1h\", \"auto\" or \"off\""
                ));
            }
        };
        if settings.max_output_tokens == Some(0) {
            return Err("max_output_tokens must be positive".into());
        }
        let send_betas = settings.send_betas.unwrap_or(defaults.send_betas);
        let compaction = match settings.context_management.as_deref() {
            None | Some("none") => {
                if settings.compact_at_tokens.is_some() || settings.compact_instructions.is_some() {
                    return Err(
                        "compact_at_tokens and compact_instructions need context_management = \
\"compact\""
                            .into(),
                    );
                }
                None
            }
            Some("compact") => {
                let at_tokens = settings
                    .compact_at_tokens
                    .unwrap_or(DEFAULT_COMPACT_AT_TOKENS);
                if at_tokens < MIN_COMPACT_AT_TOKENS {
                    return Err(format!(
                        "compact_at_tokens must be at least {MIN_COMPACT_AT_TOKENS}"
                    ));
                }
                if !send_betas {
                    return Err(format!(
                        "context_management = \"compact\" needs the {COMPACT_BETA} beta header, \
which send_betas = false turns off"
                    ));
                }
                Some(Compaction {
                    at_tokens,
                    instructions: settings
                        .compact_instructions
                        .clone()
                        .filter(|text| !text.trim().is_empty()),
                })
            }
            Some(other) => {
                return Err(format!(
                    "context_management {other:?} is not \"compact\" or \"none\""
                ));
            }
        };
        let append_only = match settings.history.as_deref() {
            None | Some("append_only") => true,
            Some("editable") => {
                if compaction.is_some() {
                    return Err(
                        "history = \"editable\" cannot be combined with context_management = \
\"compact\": xshell's own compaction could remove the provider's summary"
                            .into(),
                    );
                }
                false
            }
            Some(other) => {
                return Err(format!(
                    "history {other:?} is not \"append_only\" or \"editable\""
                ));
            }
        };
        Ok(Self {
            auth,
            api_version: settings.api_version.clone().unwrap_or(defaults.api_version),
            max_output_tokens: settings
                .max_output_tokens
                .unwrap_or(defaults.max_output_tokens),
            effort: settings.effort.clone(),
            thinking_display,
            betas: settings.betas.clone(),
            send_betas,
            cache_ttl,
            compaction,
            append_only,
        })
    }
}

impl Default for AnthropicOptions {
    fn default() -> Self {
        Self {
            auth: AnthropicAuth::default(),
            api_version: DEFAULT_API_VERSION.to_owned(),
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            effort: None,
            thinking_display: None,
            betas: Vec::new(),
            send_betas: true,
            cache_ttl: Some(CacheTtl::FiveMinutes),
            compaction: None,
            append_only: true,
        }
    }
}

pub struct AnthropicAdapter {
    client: Client,
    base_url: String,
    model: String,
    credentials: Credentials,
    vision: bool,
    max_images: Option<usize>,
    options: AnthropicOptions,
    /// Whether a request of this adapter followed a pause of
    /// [`LONG_PAUSE`] or more. The daemon builds an adapter for each turn,
    /// so this is per turn there.
    long_pause: bool,
    /// What arrived of the last response, when it failed after it began.
    failed: Option<FailedResponse>,
}

impl AnthropicAdapter {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
    ) -> Self {
        Self {
            client: crate::http_client(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            credentials: Credentials::fixed(api_key),
            vision: false,
            max_images: None,
            options: AnthropicOptions::default(),
            long_pause: false,
            failed: None,
        }
    }

    /// Send images to the model as image blocks. Without this, images are
    /// replaced by text placeholders.
    pub fn with_vision(mut self, vision: bool) -> Self {
        self.vision = vision;
        self
    }

    /// Send at most this many of the most recent images as images; earlier
    /// ones become placeholders naming them. `None` sends them all.
    pub fn with_max_images(mut self, max_images: Option<usize>) -> Self {
        self.max_images = max_images;
        self
    }

    /// Take the credential from `source` instead of a fixed key, so it can
    /// be replaced when it expires or the endpoint rejects it.
    pub fn with_credential_source(mut self, source: Arc<dyn CredentialSource>) -> Self {
        self.credentials = Credentials::source(source);
        self
    }

    pub fn with_options(mut self, options: AnthropicOptions) -> Self {
        self.options = options;
        self
    }

    fn endpoint(&self) -> String {
        match self.base_url.strip_suffix("/v1") {
            Some(root) => format!("{root}/v1/messages"),
            None => format!("{}/v1/messages", self.base_url),
        }
    }

    /// Remember a long pause before `request`, for [`CacheTtl::Auto`].
    fn note_pause(&mut self, request: &ChatRequest) {
        if request.idle_before.is_some_and(|idle| idle >= LONG_PAUSE) {
            self.long_pause = true;
        }
    }

    /// The request body for `request`.
    fn body(&self, request: &ChatRequest) -> Value {
        let laid = lay_out(
            &request.messages,
            &request.images,
            self.vision,
            self.max_images,
        );
        let (system, messages) = wire_messages(&laid);
        let mut tools: Vec<_> = request.tools.iter().collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.options.max_output_tokens,
            "messages": messages,
            "stream": true,
        });
        if !system.is_empty() {
            body["system"] = Value::Array(system);
        }
        if !tools.is_empty() {
            body["tools"] = tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                        "eager_input_streaming": true,
                    })
                })
                .collect();
        }
        if let Some(display) = &self.options.thinking_display {
            body["thinking"] = json!({"type": "adaptive", "display": display});
        }
        if let Some(effort) = &self.options.effort {
            body["output_config"] = json!({"effort": effort});
        }
        if let Some(ttl) = self.options.cache_ttl {
            place_cache_markers(&mut body, ttl.resolved(self.long_pause));
        }
        // The turn's context goes after the marked system prompt, so a new
        // context costs one uncached block, not the tools and system prompt.
        // It still precedes `messages`, so the history is written again.
        if let Some(context) = request.context.as_deref().filter(|text| !text.is_empty()) {
            let block = json!({"type": "text", "text": context});
            match body["system"].as_array_mut() {
                Some(system) => system.push(block),
                None => body["system"] = json!([block]),
            }
        }
        // A thinking block is bound to the conversation before it: the system
        // prompt, the tools and the earlier messages. xshell's history does
        // change under it: the turn context is rebuilt every turn (a client's
        // memory, say), and compaction and the history budget drop old
        // turns. Such a block is dropped rather than failing the request; the
        // model only loses that earlier reasoning.
        if self.options.send_betas && replays_thinking(&body) {
            if body.get("thinking").is_none() {
                // Replayed thinking means the model was thinking already.
                body["thinking"] = json!({"type": "adaptive"});
            }
            body["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
        }
        if let Some(compaction) = &self.options.compaction {
            let mut edit = json!({
                "type": COMPACT_EDIT,
                "trigger": {"type": "input_tokens", "value": compaction.at_tokens},
            });
            let instructions =
                compaction
                    .instructions
                    .as_deref()
                    .or(
                        (latest_compaction_summarized(&request.messages) == Some(false))
                            .then_some(NO_TOOLS_SUMMARY_PROMPT),
                    );
            if let Some(instructions) = instructions {
                edit["instructions"] = json!(instructions);
            }
            body["context_management"] = json!({"edits": [edit]});
        }
        body
    }

    /// The `anthropic-beta` values: the profile's, and those the request
    /// needs. The compaction beta is sent while compaction is on, and also
    /// whenever `body` replays a compaction block, as it does after
    /// compaction is turned off or the session moves to another Anthropic
    /// profile.
    fn betas(&self, body: &Value) -> Vec<String> {
        let mut betas = self.options.betas.clone();
        let needs_compact = self.options.compaction.is_some() || replays_compaction(body);
        if needs_compact && !betas.iter().any(|beta| beta == COMPACT_BETA) {
            betas.push(COMPACT_BETA.to_owned());
        }
        if body["thinking"].get("block_binding").is_some()
            && !betas.iter().any(|beta| beta == THINKING_BINDING_BETA)
        {
            betas.push(THINKING_BINDING_BETA.to_owned());
        }
        betas
    }

    fn request(
        &self,
        body: &Value,
        credential: Option<&str>,
    ) -> Result<reqwest::RequestBuilder, AdapterError> {
        let mut builder = self
            .client
            .post(self.endpoint())
            .header("accept", "text/event-stream")
            .header("anthropic-version", &self.options.api_version)
            .json(body);
        let betas = self.betas(body);
        if self.options.send_betas && !betas.is_empty() {
            builder = builder.header("anthropic-beta", betas.join(","));
        }
        if let Some(credential) = credential {
            crate::check_credential_endpoint(&self.base_url)?;
            builder = match self.options.auth {
                AnthropicAuth::ApiKey => builder.header("x-api-key", credential),
                AnthropicAuth::Bearer => builder.bearer_auth(credential),
            };
        }
        Ok(builder)
    }
}

/// Mark where the prompt cache should end, at the request's stability
/// boundaries. Caching is a prefix match over tools, system, then messages,
/// and the API allows four markers:
///
/// 1. The last tool, so the tools stay cached when the system prompt
///    changes (an execution record folded into it after a failed turn).
/// 2. The last block of the system prompt. The turn's context is added
///    after this marker (see [`AnthropicAdapter::body`]), so it is not part
///    of the cached prefix.
/// 3. The last block of the newest user message: the next request reads
///    everything up to here.
/// 4. The last block of the user message before it, so that a request whose
///    newest message added many blocks still finds the previous entry within
///    the API's 20-position lookback.
///
/// Every marker has the same lifetime, which keeps the API's rule that
/// longer-lived entries come before shorter ones.
fn place_cache_markers(body: &mut Value, ttl: CacheTtl) {
    let marker = ttl.marker();
    let mark_last = |blocks: &mut Value| {
        if let Some(last) = blocks.as_array_mut().and_then(|blocks| blocks.last_mut()) {
            last["cache_control"] = marker.clone();
        }
    };
    mark_last(&mut body["tools"]);
    mark_last(&mut body["system"]);
    let Some(messages) = body["messages"].as_array_mut() else {
        return;
    };
    for message in messages
        .iter_mut()
        .rev()
        .filter(|message| message["role"] == "user")
        .take(2)
    {
        mark_last(&mut message["content"]);
    }
}

/// Split laid-out messages into the `system` blocks and the `messages`
/// array.
///
/// - The leading system messages become `system` text blocks.
/// - A system message later in the history (an xshell execution record)
///   becomes user text, since the API has no system role inside `messages`.
/// - Consecutive messages of one role are merged into one message. That
///   puts every tool result that answers an assistant message, any images a
///   tool produced, and text that follows the results into the single user
///   message the API requires after a `tool_use`.
/// - Every `tool_use` gets a result: one missing from the history is
///   supplied as an error saying the call was interrupted. A result with no
///   matching call is sent as text.
fn wire_messages(laid: &[Laid<'_>]) -> (Vec<Value>, Vec<Value>) {
    let mut system = Vec::new();
    let mut messages: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let mut ids = ToolIds::default();
    // Calls of the latest assistant message still waiting for a result.
    let mut open_calls: Vec<String> = Vec::new();
    let mut leading = true;
    for message in laid {
        let role = message
            .source
            .map_or(MessageRole::User, |source| source.role.clone());
        if role == MessageRole::System && leading {
            push_text(&mut system, &message.content);
            continue;
        }
        leading = false;
        let (wire_role, blocks) = match (&role, message.source) {
            (MessageRole::Assistant, Some(source)) => {
                close_calls(&mut messages, &mut open_calls);
                // A compaction block with no summary is held back: it gives
                // the model nothing, and whether the API accepts one on input
                // is not documented.
                let stored: Vec<&Value> = replayable(source)
                    .into_iter()
                    .flatten()
                    .filter(|block| block["type"] != "compaction" || has_summary(block))
                    .collect();
                if !stored.is_empty() {
                    let blocks = stored
                        .into_iter()
                        .map(|block| {
                            let mut block = block.clone();
                            if block["type"] == "tool_use" {
                                let id = ids.wire(block["id"].as_str().unwrap_or_default());
                                open_calls.push(id.clone());
                                block["id"] = json!(id);
                            }
                            block
                        })
                        .collect();
                    messages.push(("assistant", blocks));
                    continue;
                }
                let mut blocks = Vec::new();
                push_text(&mut blocks, &message.content);
                for call in &source.tool_calls {
                    let id = ids.wire(&call.id);
                    open_calls.push(id.clone());
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": call.name,
                        "input": tool_input(call),
                    }));
                }
                ("assistant", blocks)
            }
            (MessageRole::Tool, Some(source)) => {
                let answered = source
                    .tool_call_id
                    .as_deref()
                    .map(|id| ids.wire(id))
                    .and_then(|id| {
                        let index = open_calls.iter().position(|open| *open == id)?;
                        Some(open_calls.remove(index))
                    });
                let text = if message.content.trim().is_empty() {
                    EMPTY_TOOL_RESULT
                } else {
                    &message.content
                };
                let block = match answered {
                    Some(id) => {
                        let content = if message.images.is_empty() {
                            json!(text)
                        } else {
                            let mut parts = vec![json!({"type": "text", "text": text})];
                            parts.extend(image_blocks(message));
                            Value::Array(parts)
                        };
                        json!({"type": "tool_result", "tool_use_id": id, "content": content})
                    }
                    None => json!({"type": "text", "text": format!(
                        "[result of tool {}]\n{text}",
                        source.tool_name.as_deref().unwrap_or("call")
                    )}),
                };
                ("user", vec![block])
            }
            _ => {
                let mut blocks = Vec::new();
                if role == MessageRole::System {
                    push_text(&mut blocks, &format!("[xshell] {}", message.content));
                } else {
                    push_text(&mut blocks, &message.content);
                }
                blocks.extend(image_blocks(message));
                ("user", blocks)
            }
        };
        // Anything but a result ends the results for the open calls. (An
        // assistant message closed them before its own calls opened.)
        if wire_role == "user" && !is_tool_result(&blocks) {
            close_calls(&mut messages, &mut open_calls);
        }
        if blocks.is_empty() {
            continue;
        }
        match messages.last_mut() {
            Some((last, existing)) if *last == wire_role => {
                // Tool results must come first in a user message.
                if is_tool_result(&blocks) {
                    let at = existing
                        .iter()
                        .position(|block| block["type"] != "tool_result")
                        .unwrap_or(existing.len());
                    existing.splice(at..at, blocks);
                } else {
                    existing.extend(blocks);
                }
            }
            _ => messages.push((wire_role, blocks)),
        }
    }
    close_calls(&mut messages, &mut open_calls);
    start_at_latest_compaction(&mut messages);
    let messages = messages
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect();
    (system, messages)
}

/// The stored blocks to send for an assistant message, when they came from
/// this provider. Blocks from another provider are never sent; the message's
/// text and tool calls are used instead. Blocks from another Anthropic model
/// are sent: the API drops thinking a model cannot read, unbilled.
fn replayable(message: &ChatMessage) -> Option<&Vec<Value>> {
    let stored = message.provider_blocks.as_ref()?;
    (stored.provider == PROVIDER).then_some(())?;
    stored.blocks.as_array().filter(|blocks| !blocks.is_empty())
}

/// Whether a stored compaction block carries a summary. A compaction that
/// failed to summarize yields `content: null`.
fn has_summary(block: &Value) -> bool {
    block["type"] == "compaction"
        && block["content"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
}

/// The latest compaction in the history: whether it produced a summary, or
/// `None` when there has been none. Read from the history, not kept in the
/// adapter, because the daemon builds a new adapter for each turn.
fn latest_compaction_summarized(messages: &[ChatMessage]) -> Option<bool> {
    messages
        .iter()
        .rev()
        .filter_map(replayable)
        .flat_map(|blocks| blocks.iter().rev())
        .find(|block| block["type"] == "compaction")
        .map(has_summary)
}

/// Whether a request body sends a compaction block.
/// Whether `body` sends back a thinking block of an earlier response.
fn replays_thinking(body: &Value) -> bool {
    body["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    matches!(
                        block["type"].as_str(),
                        Some("thinking" | "redacted_thinking")
                    )
                })
            })
        })
    })
}

fn replays_compaction(body: &Value) -> bool {
    body["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "compaction"))
        })
    })
}

/// Stands in for the history a compaction summarized, since a request must
/// open with a user message.
const COMPACTED_HISTORY: &str =
    "(The conversation before this point was compacted. Its summary follows.)";

/// Start the messages at the latest summarized compaction. The API ignores
/// everything before that block, so sending it would only grow every
/// request until the body exceeds the API's size limit.
fn start_at_latest_compaction(messages: &mut Vec<(&'static str, Vec<Value>)>) {
    let Some(at) = messages
        .iter()
        .rposition(|(role, blocks)| *role == "assistant" && blocks.iter().any(has_summary))
    else {
        return;
    };
    messages.drain(..at);
    messages.insert(
        0,
        (
            "user",
            vec![json!({"type": "text", "text": COMPACTED_HISTORY})],
        ),
    );
}

/// Supply an interrupted-call result for every call still open, at the head
/// of the user message that follows the assistant message, adding that user
/// message when there is none.
fn close_calls(messages: &mut Vec<(&'static str, Vec<Value>)>, open_calls: &mut Vec<String>) {
    if open_calls.is_empty() {
        return;
    }
    let results: Vec<Value> = open_calls
        .drain(..)
        .map(|id| {
            json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": INTERRUPTED_TOOL_RESULT,
                "is_error": true,
            })
        })
        .collect();
    match messages.last_mut() {
        Some((role, existing)) if *role == "user" => {
            let at = existing
                .iter()
                .position(|block| block["type"] != "tool_result")
                .unwrap_or(existing.len());
            existing.splice(at..at, results);
        }
        _ => messages.push(("user", results)),
    }
}

fn is_tool_result(blocks: &[Value]) -> bool {
    blocks
        .first()
        .is_some_and(|block| block["type"] == "tool_result")
}

fn push_text(blocks: &mut Vec<Value>, text: &str) {
    if !text.trim().is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
}

fn image_blocks<'a>(message: &'a Laid<'a>) -> impl Iterator<Item = Value> + 'a {
    message.images.iter().map(|image| {
        json!({
            "type": "image",
            "source": {"type": "base64", "media_type": image.media_type, "data": image.base64},
        })
    })
}

/// A tool call's arguments as `tool_use.input`, which must be an object.
fn tool_input(call: &ToolCall) -> Value {
    match &call.arguments {
        Value::Object(_) => call.arguments.clone(),
        Value::Null => Value::Object(Map::new()),
        other => json!({ "value": other }),
    }
}

/// Tool ids as the API accepts them: `[A-Za-z0-9_-]{1,64}`. Ids from another
/// provider (a session that switched model) are rewritten, consistently for
/// a call and its result, and kept distinct from one another.
#[derive(Default)]
struct ToolIds {
    rewritten: BTreeMap<String, String>,
    used: BTreeSet<String>,
}

impl ToolIds {
    fn wire(&mut self, id: &str) -> String {
        if let Some(wire) = self.rewritten.get(id) {
            return wire.clone();
        }
        let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        let wire = if !id.is_empty()
            && id.len() <= MAX_TOOL_ID_LEN
            && id.chars().all(valid)
            && !self.used.contains(id)
        {
            id.to_owned()
        } else {
            let mut base: String = id
                .chars()
                .map(|c| if valid(c) { c } else { '_' })
                .take(MAX_TOOL_ID_LEN - 8)
                .collect();
            if base.is_empty() {
                base = "call".into();
            }
            (1..)
                .map(|n| format!("{base}_x{n}"))
                .find(|candidate| !self.used.contains(candidate))
                .expect("an unused id exists")
        };
        self.used.insert(wire.clone());
        self.rewritten.insert(id.to_owned(), wire.clone());
        wire
    }
}

/// One server-sent event's `data`.
#[derive(Deserialize)]
struct StreamEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    content_block: Option<Value>,
    #[serde(default)]
    delta: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    message: Option<Value>,
    #[serde(default)]
    usage: Option<Value>,
}

/// A content block being streamed.
enum Block {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        /// The signature, attached only once the block is complete.
        pending_signature: String,
    },
    RedactedThinking {
        data: String,
    },
    /// The summary server-side compaction wrote, or null when it wrote none.
    Compaction {
        content: Value,
    },
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
    /// A block type this adapter does not know (a server tool's, say),
    /// kept as it started.
    Other(Value),
}

/// What a stream has delivered so far.
#[derive(Default)]
struct Collected {
    /// The model that answered, from `message_start`.
    model: Option<String>,
    content: String,
    reasoning: String,
    open: BTreeMap<usize, Block>,
    tool_calls: Vec<ToolCall>,
    tool_argument_bytes: usize,
    stop_reason: Option<String>,
    stopped: bool,
    /// Completed blocks by index, in the form they are replayed.
    blocks: BTreeMap<usize, Value>,
    /// Whether any block is thinking, which must be replayed exactly.
    thinking: bool,
    /// Compaction blocks received, with or without a summary. A compaction
    /// block must be replayed too.
    compactions: usize,
    /// Whether one of them carried a summary, so the API did compact.
    summarized: bool,
    /// The prompt size of the first compaction step of the latest
    /// `usage.iterations`: what the API summarized.
    compacted_prompt: Option<u64>,
    /// Usage as last reported: `message_start`'s, updated by `message_delta`.
    usage: Option<TokenUsage>,
    /// The compaction steps of the latest `usage.iterations`, which the
    /// top-level counts leave out.
    compaction_usage: TokenUsage,
    /// Whether any event of the response arrived.
    began: bool,
}

impl Collected {
    fn handle(
        &mut self,
        event: StreamEvent,
        events: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<(), AdapterError> {
        self.began = true;
        if self.stopped
            && matches!(
                event.kind.as_str(),
                "message_start"
                    | "message_delta"
                    | "content_block_start"
                    | "content_block_delta"
                    | "content_block_stop"
            )
        {
            // Nothing follows `message_stop`. Content that does could add
            // tool calls to a response already taken as complete (F26).
            return Err(AdapterError::InvalidResponse(
                "the agent endpoint sent data after the end of its response".into(),
            ));
        }
        match event.kind.as_str() {
            "content_block_start" => {
                let index = event_index(&event)?;
                let block = event.content_block.unwrap_or_default();
                let opened = match block["type"].as_str() {
                    Some("text") => {
                        let text = block["text"].as_str().unwrap_or_default();
                        self.text(text, events);
                        Block::Text {
                            text: text.to_owned(),
                        }
                    }
                    Some("thinking") => {
                        let thinking = block["thinking"].as_str().unwrap_or_default();
                        self.reasoning.push_str(thinking);
                        Block::Thinking {
                            thinking: thinking.to_owned(),
                            pending_signature: String::new(),
                        }
                    }
                    Some("redacted_thinking") => Block::RedactedThinking {
                        data: block["data"].as_str().unwrap_or_default().to_owned(),
                    },
                    Some("compaction") => Block::Compaction {
                        content: block.get("content").cloned().unwrap_or(Value::Null),
                    },
                    Some("tool_use") => {
                        if self.tool_calls.len() + self.open_tool_calls() >= crate::MAX_TOOL_CALLS {
                            return Err(AdapterError::InvalidResponse(format!(
                                "the agent endpoint returned more than {} tool calls",
                                crate::MAX_TOOL_CALLS
                            )));
                        }
                        let name = block["name"].as_str().unwrap_or_default().to_owned();
                        if name.is_empty() {
                            return Err(AdapterError::InvalidResponse(format!(
                                "tool call {index} has no function name"
                            )));
                        }
                        Block::ToolUse {
                            id: block["id"].as_str().unwrap_or_default().to_owned(),
                            name,
                            json: String::new(),
                        }
                    }
                    _ => Block::Other(block),
                };
                if self.open.insert(index, opened).is_some() {
                    return Err(AdapterError::InvalidResponse(format!(
                        "the agent endpoint opened content block {index} twice"
                    )));
                }
            }
            "content_block_delta" => {
                let index = event_index(&event)?;
                let delta = event.delta.unwrap_or_default();
                let Some(block) = self.open.get_mut(&index) else {
                    return Err(AdapterError::InvalidResponse(format!(
                        "the agent endpoint sent a delta for content block {index}, which is not open"
                    )));
                };
                match (delta["type"].as_str(), block) {
                    (Some("text_delta"), Block::Text { text }) => {
                        let part = delta["text"].as_str().unwrap_or_default();
                        text.push_str(part);
                        let part = part.to_owned();
                        self.text(&part, events);
                    }
                    (Some("thinking_delta"), Block::Thinking { thinking, .. }) => {
                        let part = delta["thinking"].as_str().unwrap_or_default();
                        thinking.push_str(part);
                        self.reasoning.push_str(part);
                    }
                    (
                        Some("signature_delta"),
                        Block::Thinking {
                            pending_signature, ..
                        },
                    ) => {
                        pending_signature.push_str(delta["signature"].as_str().unwrap_or_default());
                    }
                    // The whole summary arrives in one delta.
                    (Some("compaction_delta"), Block::Compaction { content }) => {
                        *content = delta.get("content").cloned().unwrap_or(Value::Null);
                    }
                    (Some("input_json_delta"), Block::ToolUse { json, .. }) => {
                        let part = delta["partial_json"].as_str().unwrap_or_default();
                        self.tool_argument_bytes = self
                            .tool_argument_bytes
                            .checked_add(part.len())
                            .filter(|size| *size <= crate::MAX_TOOL_ARGUMENT_BYTES)
                            .ok_or_else(|| {
                                AdapterError::InvalidResponse(format!(
                                    "streamed tool arguments exceed {} bytes",
                                    crate::MAX_TOOL_ARGUMENT_BYTES
                                ))
                            })?;
                        json.push_str(part);
                    }
                    // Deltas for blocks this adapter does not interpret, and
                    // delta types added later, are ignored.
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = event_index(&event)?;
                let Some(block) = self.open.remove(&index) else {
                    return Err(AdapterError::InvalidResponse(format!(
                        "the agent endpoint closed content block {index}, which is not open"
                    )));
                };
                let replayed = match block {
                    Block::ToolUse { id, name, json } => {
                        let arguments = if json.trim().is_empty() {
                            Value::Object(Map::new())
                        } else {
                            serde_json::from_str(&json).map_err(|error| {
                                AdapterError::InvalidToolArguments {
                                    tool: name.clone(),
                                    detail: error.to_string(),
                                }
                            })?
                        };
                        if !arguments.is_object() {
                            return Err(AdapterError::InvalidToolArguments {
                                tool: name,
                                detail: "the arguments are not a JSON object".into(),
                            });
                        }
                        let id = if id.is_empty() {
                            format!("anthropic-call-{index}")
                        } else {
                            id
                        };
                        let replayed = json!({
                            "type": "tool_use", "id": id, "name": name, "input": arguments,
                        });
                        self.tool_calls.push(ToolCall {
                            id,
                            name,
                            arguments,
                        });
                        replayed
                    }
                    Block::Thinking {
                        thinking,
                        pending_signature,
                    } => {
                        // Replay needs the signature; without one the block
                        // cannot be sent back, and the turn cannot continue.
                        if pending_signature.is_empty() {
                            return Err(AdapterError::InvalidResponse(format!(
                                "thinking block {index} ended without a signature"
                            )));
                        }
                        self.thinking = true;
                        json!({"type": "thinking", "thinking": thinking, "signature": pending_signature})
                    }
                    Block::RedactedThinking { data } => {
                        self.thinking = true;
                        json!({"type": "redacted_thinking", "data": data})
                    }
                    Block::Compaction { content } => {
                        self.compactions += 1;
                        // Stored as received, null included, so the next
                        // request can see that the summary failed; a null
                        // block is never sent back (see `wire_messages`).
                        let block = json!({"type": "compaction", "content": content});
                        self.summarized |= has_summary(&block);
                        block
                    }
                    Block::Text { text } => json!({"type": "text", "text": text}),
                    Block::Other(block) => block,
                };
                self.blocks.insert(index, replayed);
            }
            "message_delta" => {
                let delta = event.delta.unwrap_or_default();
                if let Some(reason) = delta["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(usage) = &event.usage {
                    self.update_usage(usage);
                }
            }
            "message_start" => {
                let message = event.message.unwrap_or_default();
                self.model = message["model"].as_str().map(str::to_owned);
                self.update_usage(&message["usage"]);
            }
            "message_stop" => self.stopped = true,
            "error" => {
                return Err(crate::stream_error(
                    &event.error.unwrap_or_else(|| json!("unknown error")),
                ));
            }
            // `ping`, and event types added later.
            _ => {}
        }
        Ok(())
    }

    fn text(&mut self, text: &str, events: &mut (dyn FnMut(AgentEvent) + Send)) {
        if !text.is_empty() {
            self.content.push_str(text);
            events(AgentEvent::TextDelta(text.to_owned()));
        }
    }

    /// Take the counts `usage` reports. `message_delta` counts are
    /// cumulative, so each one present replaces the earlier value.
    ///
    /// With compaction on, `usage.iterations` lists each sampling step of
    /// the request, and the top-level counts leave out the compaction step.
    /// The compaction steps are kept apart and added in [`Self::finish`], so
    /// the result does not depend on which event carries `iterations`, or on
    /// whether its entries carry the cache fields.
    ///
    /// When a request compacts, `message_start` reports the compaction step
    /// and `message_delta` replaces it with the message step, without a
    /// `cache_creation` breakdown. The one-hour figure is therefore taken
    /// from the message steps of `iterations` when they carry it, and is
    /// never left over from an object whose total it does not belong to.
    fn update_usage(&mut self, usage: &Value) {
        if !usage.is_object() {
            return;
        }
        if let Some(iterations) = usage["iterations"].as_array() {
            let mut total = TokenUsage::default();
            self.compacted_prompt = None;
            for step in iterations
                .iter()
                .filter(|step| step["type"] == "compaction")
            {
                let count = |field: &str| step[field].as_u64().unwrap_or(0);
                self.compacted_prompt.get_or_insert(
                    count("input_tokens")
                        + count("cache_read_input_tokens")
                        + count("cache_creation_input_tokens"),
                );
                total = total
                    + TokenUsage {
                        input: count("input_tokens"),
                        output: count("output_tokens"),
                        cache_read: count("cache_read_input_tokens"),
                        cache_write: count("cache_creation_input_tokens"),
                        cache_write_1h: step["cache_creation"]["ephemeral_1h_input_tokens"]
                            .as_u64()
                            .unwrap_or(0),
                        compactions: 0,
                    };
            }
            self.compaction_usage = total;
        }
        let mut current = self.usage.unwrap_or_default();
        let count = |field: &Value| field.as_u64();
        if let Some(tokens) = count(&usage["input_tokens"]) {
            current.input = tokens;
        }
        if let Some(tokens) = count(&usage["output_tokens"]) {
            current.output = tokens;
        }
        if let Some(tokens) = count(&usage["cache_read_input_tokens"]) {
            current.cache_read = tokens;
        }
        if let Some(tokens) = count(&usage["cache_creation_input_tokens"]) {
            if tokens != current.cache_write {
                // A new total: an earlier one-hour figure belongs to another step.
                current.cache_write_1h = current.cache_write_1h.min(tokens);
            }
            current.cache_write = tokens;
        }
        if let Some(tokens) = count(&usage["cache_creation"]["ephemeral_1h_input_tokens"]) {
            current.cache_write_1h = tokens;
        }
        if let Some(iterations) = usage["iterations"].as_array() {
            let steps: Vec<&Value> = iterations
                .iter()
                .filter(|step| step["type"] == "message")
                .collect();
            let one_hour: Option<u64> = steps
                .iter()
                .map(|step| step["cache_creation"]["ephemeral_1h_input_tokens"].as_u64())
                .sum();
            if let (false, Some(tokens)) = (steps.is_empty(), one_hour) {
                current.cache_write_1h = tokens;
            }
        }
        self.usage = Some(current);
    }

    fn open_tool_calls(&self) -> usize {
        self.open
            .values()
            .filter(|block| matches!(block, Block::ToolUse { .. }))
            .count()
    }

    /// Every token reported so far: the message steps and the compaction
    /// steps together.
    fn reported_usage(&self) -> Option<TokenUsage> {
        self.usage.map(|usage| TokenUsage {
            compactions: self.compactions as u64,
            ..usage + self.compaction_usage
        })
    }

    /// The response, once the stream has ended.
    fn finish(self, requested_model: &str) -> Result<AssistantResponse, AdapterError> {
        let calls = self.tool_calls.len() + self.open_tool_calls();
        if self.stop_reason.as_deref() == Some("max_tokens") && self.open_tool_calls() > 0 {
            // The unfinished call: blocks arrive in index order, so it is
            // the last one open.
            let tool = self.open.values().rev().find_map(|block| match block {
                Block::ToolUse { name, .. } => Some(name.clone()),
                _ => None,
            });
            return Err(AdapterError::ToolCallCutOff { calls, tool });
        }
        if !self.stopped {
            return Err(AdapterError::Interrupted(format!(
                "the response stream ended before message_stop{}",
                if calls > 0 {
                    format!("; its {calls} tool call(s) were not run")
                } else {
                    String::new()
                }
            )));
        }
        let finish_reason = match self.stop_reason.as_deref() {
            Some("end_turn" | "stop_sequence" | "compaction") | None => "stop",
            Some("tool_use") => "tool_calls",
            Some("max_tokens" | "model_context_window_exceeded") => "length",
            Some("pause_turn") => "pause",
            Some("refusal") => {
                return Err(AdapterError::InvalidResponse(
                    "the model declined to continue this request (stop reason \"refusal\")".into(),
                ));
            }
            Some(other) => {
                return Err(AdapterError::InvalidResponse(format!(
                    "the response finished with unknown stop reason {other:?}"
                )));
            }
        };
        crate::require_dispatchable(true, Some(finish_reason), self.tool_calls.len())?;
        let usage = self.reported_usage();
        // Kept only when thinking or compaction needs exact replay;
        // otherwise the text and tool calls rebuild the same message.
        // A compaction block is replayed too: the API continues from it.
        let provider_blocks = (self.thinking || self.compactions > 0).then(|| ProviderBlocks {
            provider: PROVIDER.to_owned(),
            model: self.model.unwrap_or_else(|| requested_model.to_owned()),
            blocks: self
                .blocks
                .into_values()
                .filter(|block| block["type"] != "text" || block["text"] != "")
                .collect(),
            encrypted_tokens: None,
        });
        // A block with no summary compacted nothing, so it is not reported
        // as a compaction of what the model sees; `usage.compactions` still
        // counts it. The top-level counts are the message step's: the prompt
        // the model answered from.
        let compaction = self.summarized.then(|| ProviderCompaction {
            tokens_before: self.compacted_prompt,
            tokens_after: self
                .usage
                .map(|usage| usage.input + usage.cache_read + usage.cache_write),
        });
        Ok(AssistantResponse {
            content: self.content,
            tool_calls: self.tool_calls,
            reasoning: Some(self.reasoning).filter(|text| !text.is_empty()),
            finish_reason: Some(finish_reason.to_owned()),
            provider_blocks,
            compaction,
            usage,
        })
    }
}

fn event_index(event: &StreamEvent) -> Result<usize, AdapterError> {
    event.index.ok_or_else(|| {
        AdapterError::InvalidResponse(format!("{} event without an index", event.kind))
    })
}

/// Whether a status is worth retrying: rate limits, overload and server
/// errors.
fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}

/// The wait before retry `attempt` (0-based): exponential from one second
/// with jitter, capped, and raised to what `retry-after` asks for, up to the
/// cap.
fn retry_wait(attempt: u32, status: u16, headers: &reqwest::header::HeaderMap) -> Duration {
    let cap = if status == 429 {
        RATE_LIMIT_RETRY_CAP
    } else {
        RETRY_CAP
    };
    let backoff = RETRY_BASE.saturating_mul(2_u32.saturating_pow(attempt));
    let wait = backoff.mul_f64(jitter()).min(cap);
    let asked = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok()?.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .or_else(|| {
            headers
                .get("retry-after")
                .and_then(|value| value.to_str().ok()?.trim().parse::<f64>().ok())
                .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                .map(Duration::from_secs_f64)
        });
    asked.map_or(wait, |asked| wait.max(asked.min(cap)))
}

/// A factor in 0.5–1.5, so that clients rejected together do not retry
/// together.
fn jitter() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    0.5 + f64::from(nanos % 1_000_000) / 1_000_000.0
}

#[async_trait]
impl AgentAdapter for AnthropicAdapter {
    fn descriptor(&self) -> AgentDescriptor {
        AgentDescriptor {
            id: "anthropic".into(),
            display_name: "Anthropic Messages API".into(),
            model: self.model.clone(),
            capabilities: ["chat", "streaming", "tool_calls"]
                .into_iter()
                .chain(self.vision.then_some("vision"))
                .map(String::from)
                .collect(),
        }
    }

    fn accepts_images(&self) -> bool {
        self.vision
    }

    fn append_only_history(&self) -> bool {
        self.options.append_only
    }

    fn take_credential_refreshes(&mut self) -> Vec<CredentialRefreshed> {
        self.credentials.take_refreshed()
    }

    fn take_failed_response(&mut self) -> Option<FailedResponse> {
        self.failed.take()
    }

    async fn chat_stream(
        &mut self,
        request: ChatRequest,
        events: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<AssistantResponse, AdapterError> {
        self.failed = None;
        self.note_pause(&request);
        let body = self.body(&request);
        let mut attempt = 0;
        let mut waited = Duration::ZERO;
        if self.credentials.is_some() {
            crate::check_credential_endpoint(&self.base_url)?;
        }
        let mut credential = self.credentials.current().await?;
        let mut replaced = false;
        let response = loop {
            let request = self.request(&body, credential.as_deref())?;
            let response = crate::send_with_retry(request).await?;
            let status = response.status().as_u16();
            // A rejected credential is replaced once, if its source has
            // another; a second 401 is the endpoint's answer.
            if status == 401
                && !replaced
                && let Some(rejected) = &credential
                && let Some(next) = self.credentials.after_rejection(rejected).await?
            {
                credential = Some(next);
                replaced = true;
                continue;
            }
            if !retryable_status(status) || attempt >= MAX_STATUS_RETRIES {
                break response;
            }
            let wait = retry_wait(attempt, status, response.headers());
            if waited + wait > MAX_RETRY_WAIT {
                break response;
            }
            drop(response);
            tokio::time::sleep(wait).await;
            waited += wait;
            attempt += 1;
        };

        let mut collected = Collected::default();
        let streamed = stream_lines(response, |line| {
            let Some(data) = line.trim().strip_prefix("data:") else {
                // `event:` lines repeat the type the data carries.
                return Ok(());
            };
            let data = data.trim();
            if data.is_empty() {
                return Ok(());
            }
            let event: StreamEvent = serde_json::from_str(data)
                .map_err(|error| AdapterError::InvalidResponse(error.to_string()))?;
            collected.handle(event, events)
        })
        .await;
        // Taken before `finish` consumes the collector: a response that
        // fails from here on was still generated and billed.
        let failed = collected.began.then(|| FailedResponse {
            usage: collected.reported_usage(),
        });
        let result = match streamed {
            // The API's answer to a request body over its size limit.
            Err(AdapterError::Http { status: 413, .. }) => Err(AdapterError::ContextOverflow {
                prompt_tokens: None,
                available_tokens: None,
            }),
            Err(error) => Err(error),
            Ok(()) => collected.finish(&self.model),
        };
        if result.is_err() {
            self.failed = failed;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::serve_once;
    use xshell_core::ToolDefinition;

    fn sse(events: &[Value]) -> String {
        events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect()
    }

    fn start() -> Value {
        json!({"type": "message_start", "message": {"id": "msg_1", "model": "m", "usage": {"input_tokens": 10, "output_tokens": 1}}})
    }

    fn stop(reason: &str) -> [Value; 2] {
        [
            json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ]
    }

    fn text_block(index: usize, text: &str) -> [Value; 3] {
        [
            json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": index}),
        ]
    }

    fn tool_block(index: usize, id: &str, name: &str, parts: &[&str]) -> Vec<Value> {
        let mut events = vec![json!({"type": "content_block_start", "index": index,
            "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}})];
        events.extend(parts.iter().map(|part| {
            json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "input_json_delta", "partial_json": part}})
        }));
        events.push(json!({"type": "content_block_stop", "index": index}));
        events
    }

    async fn stream_with(
        body: String,
        adapter: impl FnOnce(String) -> AnthropicAdapter,
    ) -> (Result<AssistantResponse, AdapterError>, String) {
        let (base_url, server) = serve_once("text/event-stream", body);
        let mut adapter = adapter(base_url);
        let result = adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await;
        (result, server.join().unwrap())
    }

    async fn stream(body: String) -> Result<AssistantResponse, AdapterError> {
        stream_with(body, |url| AnthropicAdapter::new(url, "m", None))
            .await
            .0
    }

    fn assert_refused(result: Result<AssistantResponse, AdapterError>, reason: &str) {
        match result {
            Err(
                error @ (AdapterError::InvalidResponse(_)
                | AdapterError::Interrupted(_)
                | AdapterError::StreamError(_)
                | AdapterError::ToolCallCutOff { .. }
                | AdapterError::InvalidToolArguments { .. }),
            ) => {
                let message = error.to_string();
                assert!(
                    message.contains(reason),
                    "expected {reason:?} in {message:?}"
                );
            }
            other => panic!("expected a refused response, got {other:?}"),
        }
    }

    #[test]
    fn settings_are_validated() {
        let ok = AnthropicOptions::from_settings(&AnthropicSettings {
            auth: Some("bearer".into()),
            effort: Some("high".into()),
            thinking: Some("adaptive".into()),
            ..AnthropicSettings::default()
        })
        .unwrap();
        assert_eq!(ok.auth, AnthropicAuth::Bearer);
        assert_eq!(ok.thinking_display.as_deref(), Some("omitted"));
        assert_eq!(ok.api_version, DEFAULT_API_VERSION);
        for (settings, reason) in [
            (
                AnthropicSettings {
                    thinking: Some("disabled".into()),
                    ..Default::default()
                },
                "budget_tokens",
            ),
            (
                AnthropicSettings {
                    effort: Some("extreme".into()),
                    ..Default::default()
                },
                "effort",
            ),
            (
                AnthropicSettings {
                    auth: Some("basic".into()),
                    ..Default::default()
                },
                "auth",
            ),
            (
                AnthropicSettings {
                    thinking_display: Some("summarized".into()),
                    ..Default::default()
                },
                "needs thinking",
            ),
            (
                AnthropicSettings {
                    max_output_tokens: Some(0),
                    ..Default::default()
                },
                "positive",
            ),
            (
                AnthropicSettings {
                    cache_ttl: Some("10m".into()),
                    ..Default::default()
                },
                "cache_ttl",
            ),
        ] {
            let error = AnthropicOptions::from_settings(&settings).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn endpoint_accepts_an_optional_v1_suffix() {
        let without = AnthropicAdapter::new("https://api.anthropic.com", "m", None);
        let with = AnthropicAdapter::new("https://gw.example/anthropic/v1/", "m", None);
        assert_eq!(without.endpoint(), "https://api.anthropic.com/v1/messages");
        assert_eq!(with.endpoint(), "https://gw.example/anthropic/v1/messages");
    }

    #[tokio::test]
    async fn streams_text_and_maps_end_turn_to_stop() {
        let mut events = vec![start()];
        events.extend(text_block(0, "hello "));
        events.push(json!({"type": "ping"}));
        events.extend(text_block(1, "world"));
        events.extend(stop("end_turn"));
        let (base_url, server) = serve_once("text/event-stream", sse(&events));
        let mut adapter = AnthropicAdapter::new(base_url, "m", None);
        let mut deltas = String::new();
        let response = adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |event| match event {
                    AgentEvent::TextDelta(delta) => deltas.push_str(&delta),
                },
            )
            .await
            .unwrap();
        server.join().unwrap();
        assert_eq!(deltas, "hello world");
        assert_eq!(response.content, "hello world");
        assert_eq!(response.finish_reason.as_deref(), Some("stop"));
    }

    #[tokio::test]
    async fn reassembles_parallel_tool_calls() {
        let mut events = vec![start()];
        events.extend(text_block(0, "Reading both."));
        events.extend(tool_block(
            1,
            "toolu_a",
            "read_file",
            &["{\"pa", "th\":\"a\"}"],
        ));
        events.extend(tool_block(2, "toolu_b", "read_file", &["{\"path\":\"b\"}"]));
        events.extend(stop("tool_use"));
        let response = stream(sse(&events)).await.unwrap();
        assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(response.tool_calls.len(), 2);
        assert_eq!(response.tool_calls[0].id, "toolu_a");
        assert_eq!(response.tool_calls[0].arguments, json!({"path": "a"}));
        assert_eq!(response.tool_calls[1].arguments, json!({"path": "b"}));
    }

    #[tokio::test]
    async fn a_call_with_no_input_has_empty_arguments() {
        let mut events = vec![start()];
        events.extend(tool_block(0, "toolu_a", "list", &[]));
        events.extend(stop("tool_use"));
        let response = stream(sse(&events)).await.unwrap();
        assert_eq!(response.tool_calls[0].arguments, json!({}));
    }

    #[tokio::test]
    async fn collects_thinking_text_as_reasoning() {
        let events = [
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "consider "}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "it"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "c2ln"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "redacted_thinking", "data": "b3BhcXVl"}}),
            json!({"type": "content_block_stop", "index": 1}),
        ];
        let mut events = events.to_vec();
        events.extend(text_block(2, "answer"));
        events.extend(stop("end_turn"));
        let response = stream(sse(&events)).await.unwrap();
        assert_eq!(response.reasoning.as_deref(), Some("consider it"));
        assert_eq!(response.content, "answer");
    }

    fn thinking_block(index: usize, thinking: &str, signature: &str) -> Vec<Value> {
        let mut events = vec![json!({"type": "content_block_start", "index": index,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""}})];
        if !thinking.is_empty() {
            events.push(json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "thinking_delta", "thinking": thinking}}));
        }
        if !signature.is_empty() {
            events.push(json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "signature_delta", "signature": signature}}));
        }
        events.push(json!({"type": "content_block_stop", "index": index}));
        events
    }

    #[tokio::test]
    async fn keeps_signed_thinking_and_tool_calls_for_replay() {
        let mut events = vec![json!({"type": "message_start",
            "message": {"id": "msg_1", "model": "claude-answered", "usage": {}}})];
        // Opus 5.5 omits the thinking text by default; the signature remains.
        events.extend(thinking_block(0, "", "c2lnLTE="));
        events.extend(tool_block(1, "toolu_a", "read_file", &["{\"path\":\"a\"}"]));
        events.extend(stop("tool_use"));
        let response = stream(sse(&events)).await.unwrap();
        let stored = response.provider_blocks.expect("thinking is kept");
        assert_eq!(stored.provider, "anthropic");
        assert_eq!(stored.model, "claude-answered", "the model that answered");
        assert_eq!(
            stored.blocks,
            json!([
                {"type": "thinking", "thinking": "", "signature": "c2lnLTE="},
                {"type": "tool_use", "id": "toolu_a", "name": "read_file", "input": {"path": "a"}},
            ])
        );
        assert!(
            response.reasoning.is_none(),
            "no readable reasoning was shown"
        );
    }

    #[tokio::test]
    async fn reports_usage_with_delta_counts_replacing_start_counts() {
        let events = [
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "m", "usage": {
                "input_tokens": 12, "output_tokens": 1,
                "cache_read_input_tokens": 4000, "cache_creation_input_tokens": 300,
                "cache_creation": {"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 200},
            }}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 57}}),
            json!({"type": "message_stop"}),
        ];
        let mut events = events.to_vec();
        events.splice(1..1, text_block(0, "x"));
        let usage = stream(sse(&events)).await.unwrap().usage.unwrap();
        assert_eq!(
            usage,
            TokenUsage {
                input: 12,
                output: 57,
                cache_read: 4000,
                cache_write: 300,
                cache_write_1h: 200,
                compactions: 0,
            }
        );
    }

    #[tokio::test]
    async fn responses_without_thinking_store_no_blocks() {
        let mut events = vec![start()];
        events.extend(text_block(0, "plain"));
        events.extend(stop("end_turn"));
        assert!(
            stream(sse(&events))
                .await
                .unwrap()
                .provider_blocks
                .is_none()
        );
    }

    #[tokio::test]
    async fn redacted_thinking_is_kept_verbatim() {
        let mut events = vec![
            start(),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "redacted_thinking", "data": "b3BhcXVl"}}),
            json!({"type": "content_block_stop", "index": 0}),
        ];
        events.extend(text_block(1, "done"));
        events.extend(stop("end_turn"));
        let stored = stream(sse(&events)).await.unwrap().provider_blocks.unwrap();
        assert_eq!(
            stored.blocks,
            json!([
                {"type": "redacted_thinking", "data": "b3BhcXVl"},
                {"type": "text", "text": "done"},
            ])
        );
    }

    #[tokio::test]
    async fn a_thinking_block_without_a_signature_is_refused() {
        let mut events = vec![start()];
        events.extend(thinking_block(0, "partial thought", ""));
        events.extend(text_block(1, "x"));
        events.extend(stop("end_turn"));
        assert_refused(stream(sse(&events)).await, "without a signature");
    }

    #[test]
    fn stored_blocks_are_replayed_exactly() {
        let a = call("toolu_a", "a");
        let blocks = json!([
            {"type": "thinking", "thinking": "", "signature": "c2lnLTE="},
            {"type": "text", "text": "Reading."},
            {"type": "tool_use", "id": "toolu_a", "name": "read_file", "input": {"path": "a"}},
        ]);
        let assistant = ChatMessage::assistant_with_tools("Reading.", vec![a.clone()])
            .with_reasoning(Some("a summary that is never sent".into()))
            .with_provider_blocks(Some(ProviderBlocks {
                provider: "anthropic".into(),
                model: "m".into(),
                blocks: blocks.clone(),
                encrypted_tokens: None,
            }));
        let body = body_for(
            vec![
                ChatMessage::user("go"),
                assistant.clone(),
                ChatMessage::tool_result(&a, "A"),
            ],
            Vec::new(),
        );
        assert_eq!(body["messages"][1]["content"], blocks);
        assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "toolu_a");
        assert!(!body.to_string().contains("never sent"));

        // Blocks another provider wrote are not sent; the message is rebuilt.
        let foreign = assistant.with_provider_blocks(Some(ProviderBlocks {
            provider: "openai".into(),
            model: "m".into(),
            blocks,
            encrypted_tokens: None,
        }));
        let body = body_for(vec![ChatMessage::user("go"), foreign], Vec::new());
        assert_eq!(
            body["messages"][1]["content"][0],
            json!({"type": "text", "text": "Reading."})
        );
    }

    #[tokio::test]
    async fn f26_nothing_is_accepted_after_message_stop() {
        let mut events = vec![start()];
        events.extend(text_block(0, "done"));
        events.push(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}));
        events.push(json!({"type": "message_stop"}));
        // A ping after the end is not content.
        let mut harmless = events.clone();
        harmless.push(json!({"type": "ping"}));
        assert_eq!(stream(sse(&harmless)).await.unwrap().content, "done");
        events.extend(tool_block(1, "toolu_a", "read_file", &["{\"path\":\"a\"}"]));
        assert_refused(stream(sse(&events)).await, "after the end of its response");
    }

    #[tokio::test]
    async fn a_stream_without_message_stop_is_refused() {
        let mut events = vec![start()];
        events.extend(tool_block(0, "toolu_a", "read_file", &["{\"path\":\"a\"}"]));
        events.push(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}));
        assert_refused(
            stream(sse(&events)).await,
            "ended before message_stop; its 1 tool call(s) were not run",
        );
        // Text alone is refused too: the text may be cut short.
        let mut events = vec![start()];
        events.extend(text_block(0, "partial"));
        assert_refused(stream(sse(&events)).await, "ended before message_stop");
    }

    #[tokio::test]
    async fn max_tokens_with_an_open_tool_call_names_the_limit() {
        let mut events = vec![start()];
        events.extend(tool_block(0, "toolu_a", "write", &["{\"text\":\"abc"]));
        events.pop(); // the block never closes
        events.extend(stop("max_tokens"));
        assert_refused(stream(sse(&events)).await, "Raise max_output_tokens");
    }

    /// Streams `events` to a new adapter, and returns what the adapter then
    /// says of a failed response.
    async fn failed_response_of(
        events: &[Value],
    ) -> (
        Result<AssistantResponse, AdapterError>,
        Option<FailedResponse>,
    ) {
        let (base_url, server) = serve_once("text/event-stream", sse(events));
        let mut adapter = AnthropicAdapter::new(base_url, "m", None);
        let result = adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await;
        server.join().unwrap();
        let failed = adapter.take_failed_response();
        assert_eq!(adapter.take_failed_response(), None, "taken once");
        (result, failed)
    }

    #[tokio::test]
    async fn a_cut_off_tool_call_names_the_call_and_keeps_its_tokens() {
        // A finished call, then one the limit stopped part-way.
        let mut events = vec![start()];
        events.extend(tool_block(0, "toolu_a", "read_file", &["{\"path\":\"a\"}"]));
        events.extend(tool_block(
            1,
            "toolu_b",
            "run_shell",
            &["{\"command\":\"cat"],
        ));
        events.pop(); // the block never closes
        events.push(
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"},
            "usage": {"output_tokens": 64_000}}),
        );
        events.push(json!({"type": "message_stop"}));
        let (result, failed) = failed_response_of(&events).await;
        match result {
            Err(AdapterError::ToolCallCutOff { calls, tool }) => {
                assert_eq!(calls, 2);
                assert_eq!(tool.as_deref(), Some("run_shell"));
            }
            other => panic!("{other:?}"),
        }
        let usage = failed.unwrap().usage.unwrap();
        assert_eq!((usage.input, usage.output), (10, 64_000));
    }

    #[tokio::test]
    async fn a_response_that_fails_after_it_began_keeps_the_tokens_reported() {
        // The connection drops after `message_delta` and before
        // `message_stop`.
        let mut events = vec![start()];
        events.extend(text_block(0, "half"));
        events.push(stop("end_turn")[0].clone());
        let (result, failed) = failed_response_of(&events).await;
        assert!(
            matches!(result, Err(AdapterError::Interrupted(_))),
            "{result:?}"
        );
        let usage = failed.unwrap().usage.unwrap();
        assert_eq!((usage.input, usage.output), (10, 5));

        // Only `message_start` arrived: its counts are what is known.
        let (result, failed) = failed_response_of(&[start()]).await;
        assert!(
            matches!(result, Err(AdapterError::Interrupted(_))),
            "{result:?}"
        );
        let usage = failed.unwrap().usage.unwrap();
        assert_eq!((usage.input, usage.output), (10, 1));

        // Nothing arrived, so there is no response to count.
        let (result, failed) = failed_response_of(&[]).await;
        assert!(result.is_err());
        assert_eq!(failed, None);

        // A response that succeeded reports its tokens itself.
        let mut events = vec![start()];
        events.extend(text_block(0, "done"));
        events.extend(stop("end_turn"));
        let (result, failed) = failed_response_of(&events).await;
        assert_eq!(result.unwrap().usage.unwrap().output, 5);
        assert_eq!(failed, None);
    }

    #[tokio::test]
    async fn truncated_tool_calls_are_not_dispatched_after_max_tokens() {
        let mut events = vec![start()];
        events.extend(tool_block(0, "toolu_a", "read_file", &["{\"path\":\"a\"}"]));
        events.extend(stop("max_tokens"));
        assert_refused(stream(sse(&events)).await, "output token limit");
    }

    #[tokio::test]
    async fn invalid_eager_tool_json_is_refused() {
        let mut events = vec![start()];
        events.extend(tool_block(0, "toolu_a", "read_file", &["{\"path\":"]));
        events.extend(stop("tool_use"));
        assert_refused(
            stream(sse(&events)).await,
            "invalid arguments for tool read_file",
        );
        let mut events = vec![start()];
        events.extend(tool_block(0, "toolu_a", "read_file", &["[1]"]));
        events.extend(stop("tool_use"));
        assert_refused(stream(sse(&events)).await, "not a JSON object");
    }

    #[tokio::test]
    async fn refusal_and_unknown_stop_reasons_fail_the_response() {
        let mut events = vec![start()];
        events.extend(stop("refusal"));
        assert_refused(stream(sse(&events)).await, "declined");
        let mut events = vec![start()];
        events.extend(stop("something_new"));
        assert_refused(stream(sse(&events)).await, "unknown stop reason");
    }

    #[tokio::test]
    async fn stop_reasons_map_to_finish_reasons() {
        for (reason, expected) in [
            ("stop_sequence", "stop"),
            ("max_tokens", "length"),
            ("model_context_window_exceeded", "length"),
            ("pause_turn", "pause"),
        ] {
            let mut events = vec![start()];
            events.extend(text_block(0, "x"));
            events.extend(stop(reason));
            let response = stream(sse(&events)).await.unwrap();
            assert_eq!(
                response.finish_reason.as_deref(),
                Some(expected),
                "{reason}"
            );
        }
    }

    #[tokio::test]
    async fn mid_stream_errors_fail_the_response() {
        let mut events = vec![start()];
        events.extend(text_block(0, "x"));
        events.push(json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}));
        assert_refused(stream(sse(&events)).await, "Overloaded");
    }

    #[tokio::test]
    async fn sends_headers_and_settings() {
        let mut events = vec![start()];
        events.extend(text_block(0, "x"));
        events.extend(stop("end_turn"));
        let (_, request) = stream_with(sse(&events), |url| {
            AnthropicAdapter::new(url, "claude-test", Some("secret".into())).with_options(
                AnthropicOptions {
                    auth: AnthropicAuth::Bearer,
                    effort: Some("high".into()),
                    thinking_display: Some("summarized".into()),
                    max_output_tokens: 64_000,
                    betas: vec!["beta-a".into(), "beta-b".into()],
                    ..AnthropicOptions::default()
                },
            )
        })
        .await;
        let body: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["max_tokens"], 64_000);
        assert_eq!(body["stream"], true);
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        // No sampling parameter is ever sent: the 5.x models reject them.
        for field in ["temperature", "top_p", "top_k", "tool_choice"] {
            assert!(body.get(field).is_none(), "{field} was sent");
        }
    }

    /// The JSON body sent for `messages` and `tools`, without cache markers.
    fn body_for(messages: Vec<ChatMessage>, tools: Vec<ToolDefinition>) -> Value {
        AnthropicAdapter::new("https://api.anthropic.com", "m", None)
            .with_options(AnthropicOptions {
                cache_ttl: None,
                ..AnthropicOptions::default()
            })
            .body(&ChatRequest::new(messages, tools))
    }

    /// The body as sent with caching at `ttl`.
    fn cached_body(messages: Vec<ChatMessage>, tools: Vec<ToolDefinition>, ttl: CacheTtl) -> Value {
        AnthropicAdapter::new("https://api.anthropic.com", "m", None)
            .with_options(AnthropicOptions {
                cache_ttl: Some(ttl),
                ..AnthropicOptions::default()
            })
            .body(&ChatRequest::new(messages, tools))
    }

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: "d".into(),
            parameters: json!({"type": "object"}),
        }
    }

    /// Every block carrying a cache marker, by its JSON pointer.
    fn markers(body: &Value) -> Vec<String> {
        fn walk(value: &Value, path: String, found: &mut Vec<String>) {
            match value {
                Value::Object(map) => {
                    if map.contains_key("cache_control") {
                        found.push(path.clone());
                    }
                    for (key, child) in map {
                        if key != "cache_control" {
                            walk(child, format!("{path}/{key}"), found);
                        }
                    }
                }
                Value::Array(items) => {
                    for (index, child) in items.iter().enumerate() {
                        walk(child, format!("{path}/{index}"), found);
                    }
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        walk(body, String::new(), &mut found);
        found
    }

    fn without_markers(mut body: Value) -> Value {
        fn strip(value: &mut Value) {
            match value {
                Value::Object(map) => {
                    map.remove("cache_control");
                    map.values_mut().for_each(strip);
                }
                Value::Array(items) => items.iter_mut().for_each(strip),
                _ => {}
            }
        }
        strip(&mut body);
        body
    }

    /// A tool loop's history after `rounds` read_file round trips.
    fn tool_loop(rounds: usize) -> Vec<ChatMessage> {
        let mut history = vec![
            ChatMessage::system("You are xshell."),
            ChatMessage::user("go"),
        ];
        for round in 0..rounds {
            let call = call(&format!("toolu_{round}"), &format!("f{round}"));
            history.push(ChatMessage::assistant_with_tools("", vec![call.clone()]));
            history.push(ChatMessage::tool_result(&call, format!("contents {round}")));
        }
        history
    }

    #[test]
    fn cache_markers_sit_on_tools_system_and_the_two_newest_user_messages() {
        let body = cached_body(
            tool_loop(3),
            vec![tool("b"), tool("a")],
            CacheTtl::FiveMinutes,
        );
        assert_eq!(
            markers(&body),
            [
                "/messages/4/content/0",
                "/messages/6/content/0",
                "/system/0",
                "/tools/1"
            ]
        );
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(body["tools"][1]["name"], "b", "the last tool after sorting");
    }

    #[test]
    fn without_a_system_prompt_the_last_tool_is_still_marked() {
        let body = cached_body(
            vec![ChatMessage::user("go")],
            vec![tool("b"), tool("a")],
            CacheTtl::OneHour,
        );
        assert_eq!(markers(&body), ["/messages/0/content/0", "/tools/1"]);
        assert_eq!(
            body["tools"][1]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    /// The lifetimes of the markers in `body`, one per marker.
    fn marker_lifetimes(body: &Value) -> Vec<&str> {
        markers(body)
            .iter()
            .map(|pointer| {
                body.pointer(&format!("{pointer}/cache_control/ttl"))
                    .and_then(Value::as_str)
                    .unwrap_or("5m")
            })
            .collect()
    }

    #[test]
    fn the_auto_lifetime_is_an_hour_from_the_first_long_pause_on() {
        let mut adapter = AnthropicAdapter::new("https://api.anthropic.com", "m", None)
            .with_options(AnthropicOptions {
                cache_ttl: Some(CacheTtl::Auto),
                ..AnthropicOptions::default()
            });
        let mut send = |idle: Option<Duration>| {
            let mut request = ChatRequest::new(tool_loop(2), vec![tool("a")]);
            request.idle_before = idle;
            adapter.note_pause(&request);
            adapter.body(&request)
        };
        for (idle, expected) in [
            (None, "5m"),
            (Some(Duration::from_secs(20)), "5m"),
            (Some(LONG_PAUSE - Duration::from_secs(1)), "5m"),
            (Some(LONG_PAUSE), "1h"),
            // Stays at an hour: later entries must not be shorter-lived
            // than the turn's next slow tool.
            (Some(Duration::from_secs(2)), "1h"),
            (None, "1h"),
        ] {
            let body = send(idle);
            assert_eq!(marker_lifetimes(&body), [expected; 4], "after {idle:?}");
        }
    }

    #[test]
    fn every_cache_ttl_setting_is_read() {
        for (setting, expected) in [
            (None, Some(CacheTtl::FiveMinutes)),
            (Some("5m"), Some(CacheTtl::FiveMinutes)),
            (Some("1h"), Some(CacheTtl::OneHour)),
            (Some("auto"), Some(CacheTtl::Auto)),
            (Some("off"), None),
        ] {
            let options = AnthropicOptions::from_settings(&AnthropicSettings {
                cache_ttl: setting.map(str::to_owned),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(options.cache_ttl, expected, "{setting:?}");
        }
    }

    #[test]
    fn a_fixed_lifetime_ignores_pauses() {
        for (ttl, expected) in [(CacheTtl::FiveMinutes, "5m"), (CacheTtl::OneHour, "1h")] {
            let mut adapter = AnthropicAdapter::new("https://api.anthropic.com", "m", None)
                .with_options(AnthropicOptions {
                    cache_ttl: Some(ttl),
                    ..AnthropicOptions::default()
                });
            let mut request = ChatRequest::new(tool_loop(2), vec![tool("a")]);
            request.idle_before = Some(Duration::from_secs(3600));
            adapter.note_pause(&request);
            assert_eq!(marker_lifetimes(&adapter.body(&request)), [expected; 4]);
        }
    }

    /// The body for `messages` with `context` as the turn's context.
    fn body_with_context(messages: Vec<ChatMessage>, context: &str) -> Value {
        let mut request = ChatRequest::new(messages, vec![tool("a")]);
        request.context = Some(context.into());
        AnthropicAdapter::new("https://api.anthropic.com", "m", None)
            .with_options(AnthropicOptions {
                cache_ttl: Some(CacheTtl::FiveMinutes),
                ..AnthropicOptions::default()
            })
            .body(&request)
    }

    #[test]
    fn the_turn_context_follows_the_marked_system_prompt() {
        let body = body_with_context(tool_loop(1), "It is Tuesday.");
        assert_eq!(
            body["system"],
            json!([
                {"type": "text", "text": "You are xshell.", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "It is Tuesday."},
            ])
        );
        // At most four markers are allowed.
        assert!(markers(&body).len() <= 4);

        // A new turn with a different context keeps the marked prefix (tools
        // and the system prompt) byte for byte.
        let next = body_with_context(tool_loop(2), "It is Wednesday.");
        assert_eq!(next["tools"], body["tools"]);
        assert_eq!(next["system"][0], body["system"][0]);
        assert_ne!(next["system"][1], body["system"][1]);

        // With no system prompt, the context is the only system block and
        // carries no marker; the last tool still does.
        let bare = body_with_context(vec![ChatMessage::user("go")], "It is Tuesday.");
        assert_eq!(
            bare["system"],
            json!([{"type": "text", "text": "It is Tuesday."}])
        );
        assert_eq!(markers(&bare), ["/messages/0/content/0", "/tools/0"]);
    }

    #[test]
    fn markers_go_after_images_and_never_on_thinking() {
        let (image, bytes) = crate::images::tests::image(7, "plot.png");
        let a = call("toolu_a", "a");
        let assistant = ChatMessage::assistant_with_tools("", vec![a.clone()])
            .with_provider_blocks(Some(ProviderBlocks {
                provider: "anthropic".into(),
                model: "m".into(),
                blocks: json!([
                    {"type": "thinking", "thinking": "", "signature": "c2lnLTE="},
                    {"type": "tool_use", "id": "toolu_a", "name": "read_file", "input": {"path": "a"}},
                ]),
                encrypted_tokens: None,
            }));
        let mut request = ChatRequest::new(
            vec![
                ChatMessage::user("go"),
                assistant,
                ChatMessage::tool_result(&a, "rendered").with_images([image.clone()]),
            ],
            Vec::new(),
        );
        request.images = [(image.sha256().to_owned(), std::sync::Arc::new(bytes))].into();
        let body = AnthropicAdapter::new("https://api.anthropic.com", "m", None)
            .with_vision(true)
            .with_options(AnthropicOptions {
                cache_ttl: Some(CacheTtl::FiveMinutes),
                ..AnthropicOptions::default()
            })
            .body(&request);
        let found = markers(&body);
        assert_eq!(
            found,
            [
                "/messages/0/content/0",
                format!(
                    "/messages/2/content/{}",
                    body["messages"][2]["content"].as_array().unwrap().len() - 1
                )
                .as_str()
            ]
        );
        let last = body["messages"][2]["content"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        assert_eq!(
            last["type"], "image",
            "the marker is on the last block, the image"
        );
        assert!(!body["messages"][1].to_string().contains("cache_control"));
    }

    #[test]
    fn caching_off_sends_no_markers() {
        assert!(markers(&body_for(tool_loop(3), vec![tool("a")])).is_empty());
    }

    #[test]
    fn each_request_is_the_previous_one_plus_new_messages() {
        // The cache is a prefix match: with markers removed, every request in
        // a tool loop must start with the previous request byte for byte.
        let tools = vec![tool("read_file"), tool("write")];
        let mut previous: Option<Value> = None;
        for rounds in 0..6 {
            let body = without_markers(cached_body(
                tool_loop(rounds),
                tools.clone(),
                CacheTtl::FiveMinutes,
            ));
            if let Some(previous) = previous {
                assert_eq!(body["tools"], previous["tools"]);
                assert_eq!(body["system"], previous["system"]);
                let (now, before) = (
                    body["messages"].as_array().unwrap(),
                    previous["messages"].as_array().unwrap(),
                );
                assert_eq!(&now[..before.len()], &before[..], "round {rounds}");
                assert_eq!(
                    serde_json::to_string(&now[..before.len()]).unwrap(),
                    serde_json::to_string(&before[..]).unwrap()
                );
            }
            previous = Some(body);
        }
    }

    fn call(id: &str, path: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "read_file".into(),
            arguments: json!({"path": path}),
        }
    }

    #[test]
    fn maps_system_tools_and_grouped_results() {
        let (a, b) = (call("toolu_a", "a"), call("toolu_b", "b"));
        let body = body_for(
            vec![
                ChatMessage::system("You are xshell."),
                ChatMessage::user("read a and b"),
                ChatMessage::assistant_with_tools("Reading.", vec![a.clone(), b.clone()]),
                ChatMessage::tool_result(&a, "A"),
                ChatMessage::tool_result(&b, ""),
                ChatMessage::user("now summarise"),
            ],
            vec![
                ToolDefinition {
                    name: "write".into(),
                    description: "w".into(),
                    parameters: json!({"type": "object"}),
                },
                ToolDefinition {
                    name: "read_file".into(),
                    description: "r".into(),
                    parameters: json!({"type": "object"}),
                },
            ],
        );
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "You are xshell."}])
        );
        assert_eq!(body["tools"][0]["name"], "read_file", "tools are sorted");
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        assert_eq!(body["tools"][1]["input_schema"], json!({"type": "object"}));
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "read a and b"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Reading."},
                    {"type": "tool_use", "id": "toolu_a", "name": "read_file", "input": {"path": "a"}},
                    {"type": "tool_use", "id": "toolu_b", "name": "read_file", "input": {"path": "b"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_a", "content": "A"},
                    {"type": "tool_result", "tool_use_id": "toolu_b", "content": "(no output)"},
                    {"type": "text", "text": "now summarise"},
                ]},
            ])
        );
    }

    #[test]
    fn repairs_unanswered_calls_and_orphan_results() {
        let (a, b) = (call("toolu_a", "a"), call("toolu_b", "b"));
        let orphan = call("toolu_gone", "c");
        let body = body_for(
            vec![
                ChatMessage::user("go"),
                ChatMessage::assistant_with_tools("", vec![a.clone(), b]),
                ChatMessage::tool_result(&a, "A"),
                ChatMessage::system("xshell execution record: the turn was interrupted"),
                ChatMessage::tool_result(&orphan, "late"),
            ],
            Vec::new(),
        );
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[1]["content"].as_array().unwrap().len(),
            2,
            "no empty text block"
        );
        let user = messages[2]["content"].as_array().unwrap();
        assert_eq!(user[0]["tool_use_id"], "toolu_a");
        assert_eq!(user[1]["tool_use_id"], "toolu_b");
        assert_eq!(user[1]["is_error"], true);
        assert_eq!(
            user[2],
            json!({"type": "text", "text": "[xshell] xshell execution record: the turn was interrupted"})
        );
        assert_eq!(user[3]["text"], "[result of tool read_file]\nlate");
    }

    #[test]
    fn a_trailing_unanswered_call_gets_a_result() {
        let a = call("toolu_a", "a");
        let body = body_for(
            vec![
                ChatMessage::user("go"),
                ChatMessage::assistant_with_tools("", vec![a]),
            ],
            Vec::new(),
        );
        assert_eq!(body["messages"][2]["content"][0]["is_error"], true);
    }

    #[test]
    fn foreign_tool_ids_are_rewritten_consistently() {
        let a = call("call:1/x", "a");
        let b = call("call_1_x", "b");
        let body = body_for(
            vec![
                ChatMessage::user("go"),
                ChatMessage::assistant_with_tools("", vec![a.clone(), b.clone()]),
                ChatMessage::tool_result(&a, "A"),
                ChatMessage::tool_result(&b, "B"),
            ],
            Vec::new(),
        );
        let calls = &body["messages"][1]["content"];
        let results = &body["messages"][2]["content"];
        let (id_a, id_b) = (
            calls[0]["id"].as_str().unwrap(),
            calls[1]["id"].as_str().unwrap(),
        );
        assert_ne!(id_a, id_b);
        assert_eq!(id_b, "call_1_x", "a valid id is kept");
        assert!(
            id_a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
        assert_eq!(results[0]["tool_use_id"], id_a);
        assert_eq!(results[1]["tool_use_id"], id_b);
        let long = ToolIds::default().wire(&"x".repeat(100));
        assert!(long.len() <= MAX_TOOL_ID_LEN);
    }

    #[test]
    fn images_are_sent_as_base64_blocks() {
        let (image, bytes) = crate::images::tests::image(7, "plot.png");
        let images: xshell_core::ImageBytes =
            [(image.sha256().to_owned(), std::sync::Arc::new(bytes))].into();
        let mut request = ChatRequest::new(
            vec![ChatMessage::user("look").with_images([image])],
            Vec::new(),
        );
        request.images = images;
        let body = AnthropicAdapter::new("https://api.anthropic.com", "m", None)
            .with_vision(true)
            .body(&request);
        let content = &body["messages"][0]["content"];
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert!(
            content[1]["source"]["data"]
                .as_str()
                .is_some_and(|d| !d.is_empty())
        );
    }

    #[test]
    fn identical_histories_give_identical_bodies() {
        let history = || {
            vec![
                ChatMessage::system("s"),
                ChatMessage::user("u"),
                ChatMessage::assistant("a"),
            ]
        };
        assert_eq!(
            serde_json::to_string(&body_for(history(), Vec::new())).unwrap(),
            serde_json::to_string(&body_for(history(), Vec::new())).unwrap()
        );
    }

    #[test]
    fn retry_waits_grow_honour_retry_after_and_stay_capped() {
        let none = reqwest::header::HeaderMap::new();
        let first = retry_wait(0, 529, &none);
        assert!(first >= Duration::from_millis(500) && first <= Duration::from_millis(1500));
        assert!(retry_wait(10, 529, &none) <= RETRY_CAP);
        assert!(retry_wait(10, 429, &none) <= RATE_LIMIT_RETRY_CAP);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "20".parse().unwrap());
        assert!(retry_wait(0, 429, &headers) >= Duration::from_secs(20));
        headers.insert("retry-after", "600".parse().unwrap());
        assert_eq!(retry_wait(0, 429, &headers), RATE_LIMIT_RETRY_CAP);
        assert!(retryable_status(529) && retryable_status(429) && !retryable_status(400));
    }

    fn compacting(at_tokens: u64) -> AnthropicOptions {
        AnthropicOptions {
            cache_ttl: None,
            compaction: Some(Compaction {
                at_tokens,
                instructions: None,
            }),
            ..AnthropicOptions::default()
        }
    }

    #[test]
    fn compaction_settings_are_validated() {
        let settings = |management: Option<&str>, at: Option<u64>| AnthropicSettings {
            context_management: management.map(str::to_owned),
            compact_at_tokens: at,
            ..AnthropicSettings::default()
        };
        let options = AnthropicOptions::from_settings(&settings(Some("compact"), None)).unwrap();
        assert_eq!(
            options.compaction,
            Some(Compaction {
                at_tokens: DEFAULT_COMPACT_AT_TOKENS,
                instructions: None
            })
        );
        let options =
            AnthropicOptions::from_settings(&settings(Some("compact"), Some(400_000))).unwrap();
        assert_eq!(options.compaction.unwrap().at_tokens, 400_000);
        assert_eq!(
            AnthropicOptions::from_settings(&settings(None, None))
                .unwrap()
                .compaction,
            None
        );
        for (bad, reason) in [
            (settings(Some("compact"), Some(10_000)), "at least 50000"),
            (settings(None, Some(400_000)), "need context_management"),
            (
                settings(Some("none"), Some(400_000)),
                "need context_management",
            ),
            (settings(Some("summarize"), None), "is not \"compact\""),
            (
                AnthropicSettings {
                    send_betas: Some(false),
                    ..settings(Some("compact"), None)
                },
                "send_betas = false",
            ),
        ] {
            let error = AnthropicOptions::from_settings(&bad).unwrap_err();
            assert!(error.contains(reason), "{error:?} lacks {reason:?}");
        }
    }

    #[test]
    fn compaction_sends_the_edit_and_its_beta() {
        let adapter = AnthropicAdapter::new("https://api.anthropic.com", "m", None)
            .with_options(compacting(400_000));
        let body = adapter.body(&ChatRequest::new(vec![ChatMessage::user("hi")], Vec::new()));
        assert_eq!(
            body["context_management"],
            json!({"edits": [{"type": "compact_20260112",
                "trigger": {"type": "input_tokens", "value": 400_000}}]})
        );
        assert_eq!(adapter.betas(&body), vec![COMPACT_BETA.to_owned()]);
        // A profile that already lists the beta does not get it twice.
        let listed = AnthropicAdapter::new("https://api.anthropic.com", "m", None).with_options(
            AnthropicOptions {
                betas: vec!["beta-a".into(), COMPACT_BETA.into()],
                ..compacting(400_000)
            },
        );
        assert_eq!(
            listed.betas(&body),
            vec!["beta-a".to_owned(), COMPACT_BETA.to_owned()]
        );
        // Without compaction, neither is sent.
        let plain = AnthropicAdapter::new("https://api.anthropic.com", "m", None);
        let body = plain.body(&ChatRequest::new(vec![ChatMessage::user("hi")], Vec::new()));
        assert!(body.get("context_management").is_none());
        assert!(plain.betas(&body).is_empty());
    }

    fn compacted_assistant(content: Value) -> ChatMessage {
        ChatMessage::assistant("continuing").with_provider_blocks(Some(ProviderBlocks {
            provider: "anthropic".into(),
            model: "m".into(),
            blocks: json!([
                {"type": "compaction", "content": content},
                {"type": "text", "text": "continuing"},
            ]),
            encrypted_tokens: None,
        }))
    }

    fn thinking_assistant() -> ChatMessage {
        ChatMessage::assistant("answer").with_provider_blocks(Some(ProviderBlocks {
            provider: "anthropic".into(),
            model: "m".into(),
            blocks: json!([
                {"type": "thinking", "thinking": "", "signature": "c2lnLTE="},
                {"type": "text", "text": "answer"},
            ]),
            encrypted_tokens: None,
        }))
    }

    #[test]
    fn a_think_level_is_adaptive_thinking_at_that_effort() {
        let body = |settings: &AnthropicSettings, think: Option<xshell_core::ThinkLevel>| {
            let options = AnthropicOptions::from_settings(&settings.with_think(think)).unwrap();
            AnthropicAdapter::new("https://api.anthropic.com", "m", None)
                .with_options(options)
                .body(&ChatRequest::new(vec![ChatMessage::user("hi")], Vec::new()))
        };
        let plain = AnthropicSettings::default();
        let high = body(&plain, Some(xshell_core::ThinkLevel::High));
        assert_eq!(
            high["thinking"],
            json!({"type": "adaptive", "display": "omitted"})
        );
        assert_eq!(high["output_config"], json!({"effort": "high"}));
        let off = body(&plain, Some(xshell_core::ThinkLevel::Off));
        assert!(off.get("thinking").is_none(), "{off}");
        assert!(off.get("output_config").is_none(), "{off}");
        let unset = body(&plain, None);
        assert!(unset.get("thinking").is_none() && unset.get("output_config").is_none());
        // A profile that thinks with a summarized display is turned off
        // cleanly, keeping its effort.
        let thinking = AnthropicSettings {
            effort: Some("medium".into()),
            thinking: Some("adaptive".into()),
            thinking_display: Some("summarized".into()),
            ..Default::default()
        };
        let off = body(&thinking, Some(xshell_core::ThinkLevel::Off));
        assert!(off.get("thinking").is_none(), "{off}");
        assert_eq!(off["output_config"], json!({"effort": "medium"}));
        let xhigh = body(&thinking, Some(xshell_core::ThinkLevel::Xhigh));
        assert_eq!(xhigh["thinking"]["display"], "summarized");
        assert_eq!(xhigh["output_config"], json!({"effort": "medium"}));
    }

    #[test]
    fn replayed_thinking_is_dropped_rather_than_refused_when_the_conversation_changed() {
        let history = vec![
            ChatMessage::user("first"),
            thinking_assistant(),
            ChatMessage::user("second"),
        ];
        let plain = AnthropicAdapter::new("https://api.anthropic.com", "m", None);
        let body = plain.body(&ChatRequest::new(history.clone(), Vec::new()));
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}})
        );
        assert_eq!(plain.betas(&body), vec![THINKING_BINDING_BETA.to_owned()]);

        // A configured display is kept.
        let shown = AnthropicAdapter::new("https://api.anthropic.com", "m", None).with_options(
            AnthropicOptions {
                thinking_display: Some("summarized".into()),
                ..AnthropicOptions::default()
            },
        );
        let body = shown.body(&ChatRequest::new(history.clone(), Vec::new()));
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(
            body["thinking"]["block_binding"]["prefix_mismatch_behavior"],
            "drop_block"
        );

        // Nothing to bind on a first turn, and nothing without beta headers.
        let first = plain.body(&ChatRequest::new(vec![ChatMessage::user("hi")], Vec::new()));
        assert!(first.get("thinking").is_none());
        assert!(plain.betas(&first).is_empty());
        let quiet = AnthropicAdapter::new("https://api.anthropic.com", "m", None).with_options(
            AnthropicOptions {
                send_betas: false,
                ..AnthropicOptions::default()
            },
        );
        let body = quiet.body(&ChatRequest::new(history, Vec::new()));
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn a_replayed_compaction_block_brings_its_beta_when_compaction_is_off() {
        let plain = AnthropicAdapter::new("https://api.anthropic.com", "m", None);
        let body = plain.body(&ChatRequest::new(
            vec![
                ChatMessage::user("task"),
                compacted_assistant(json!("<summary>s</summary>")),
                ChatMessage::user("next"),
            ],
            Vec::new(),
        ));
        assert!(body.get("context_management").is_none());
        assert_eq!(plain.betas(&body), vec![COMPACT_BETA.to_owned()]);
    }

    #[test]
    fn requests_start_at_the_latest_summarized_compaction() {
        let history = vec![
            ChatMessage::system("s"),
            ChatMessage::user("first task"),
            ChatMessage::assistant("old answer"),
            ChatMessage::user("second task"),
            compacted_assistant(json!("<summary>one</summary>")),
            ChatMessage::user("third task"),
            compacted_assistant(json!("<summary>two</summary>")),
            ChatMessage::user("fourth task"),
        ];
        let body = body_for(history, Vec::new());
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "{messages:#?}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"][0]["text"], COMPACTED_HISTORY);
        assert_eq!(
            messages[1]["content"][0]["content"],
            "<summary>two</summary>"
        );
        assert_eq!(messages[2]["content"][0]["text"], "fourth task");
        assert!(!body.to_string().contains("first task"));
        assert_eq!(body["system"][0]["text"], "s", "the system prompt is kept");
    }

    #[test]
    fn a_compaction_with_no_summary_is_held_back_and_cuts_nothing() {
        let history = vec![
            ChatMessage::user("task"),
            compacted_assistant(Value::Null),
            ChatMessage::user("next"),
        ];
        let body = body_for(history, Vec::new());
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["content"][0]["text"], "task");
        assert_eq!(
            messages[1]["content"],
            json!([{"type": "text", "text": "continuing"}])
        );
        assert!(!replays_compaction(&body));
    }

    fn compaction_block(index: usize, content: Value) -> [Value; 3] {
        [
            json!({"type": "content_block_start", "index": index,
                "content_block": {"type": "compaction", "content": null}}),
            json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "compaction_delta", "content": content}}),
            json!({"type": "content_block_stop", "index": index}),
        ]
    }

    #[test]
    fn the_history_is_append_only_unless_the_profile_says_editable() {
        let options = |history: Option<&str>, management: Option<&str>| {
            AnthropicOptions::from_settings(&AnthropicSettings {
                history: history.map(str::to_owned),
                context_management: management.map(str::to_owned),
                ..AnthropicSettings::default()
            })
        };
        let adapter = |options: AnthropicOptions| {
            AnthropicAdapter::new("https://api.anthropic.com", "m", None).with_options(options)
        };
        assert!(
            AnthropicAdapter::new("https://api.anthropic.com", "m", None).append_only_history()
        );
        assert!(adapter(options(None, None).unwrap()).append_only_history());
        assert!(
            adapter(options(Some("append_only"), Some("compact")).unwrap()).append_only_history()
        );
        assert!(!adapter(options(Some("editable"), None).unwrap()).append_only_history());
        assert!(
            options(Some("editable"), Some("compact"))
                .unwrap_err()
                .contains("cannot be combined")
        );
        assert!(
            options(Some("rolling"), None)
                .unwrap_err()
                .contains("\"editable\"")
        );
    }

    #[test]
    fn an_execution_record_left_in_place_is_sent_as_user_text() {
        // With an append-only history the engine does not fold records into
        // the system prompt, so the prompt is the same before and after one.
        let adapter = AnthropicAdapter::new("https://api.anthropic.com", "m", None);
        let turn = vec![
            ChatMessage::system("You are helpful."),
            ChatMessage::user("first"),
            ChatMessage::assistant("answer"),
        ];
        let before = adapter.body(&ChatRequest::new(turn.clone(), Vec::new()));
        let mut later = turn;
        later.push(ChatMessage::system(
            "xshell execution record: the turn failed",
        ));
        later.push(ChatMessage::user("second"));
        let after = adapter.body(&ChatRequest::new(later, Vec::new()));
        assert_eq!(after["system"][0]["text"], before["system"][0]["text"]);
        assert_eq!(after["system"].as_array().unwrap().len(), 1);
        let last = after["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(
            last["content"][0]["text"],
            "[xshell] xshell execution record: the turn failed"
        );
        assert_eq!(last["content"][1]["text"], "second");
    }

    #[tokio::test]
    async fn a_compaction_block_is_kept_for_replay_and_its_tokens_counted() {
        let mut events = vec![start()];
        events.extend(compaction_block(0, json!("<summary>state</summary>")));
        events.extend(text_block(1, "continuing"));
        events.extend(tool_block(
            2,
            "toolu_1",
            "run_shell",
            &[r#"{"command":"ls"}"#],
        ));
        events.push(
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
            "usage": {"input_tokens": 30, "output_tokens": 40,
                "cache_read_input_tokens": 0, "cache_creation_input_tokens": 3000,
                "iterations": [
                    {"type": "compaction", "input_tokens": 180_000, "output_tokens": 3500},
                    {"type": "message", "input_tokens": 30, "output_tokens": 40,
                        "cache_read_input_tokens": 0, "cache_creation_input_tokens": 3000},
                ]}}),
        );
        events.push(json!({"type": "message_stop"}));
        let response = stream(sse(&events)).await.unwrap();
        let blocks = response.provider_blocks.expect("blocks kept for replay");
        assert_eq!(
            blocks.blocks,
            json!([
                {"type": "compaction", "content": "<summary>state</summary>"},
                {"type": "text", "text": "continuing"},
                {"type": "tool_use", "id": "toolu_1", "name": "run_shell", "input": {"command": "ls"}},
            ])
        );
        assert_eq!(
            response.usage,
            Some(TokenUsage {
                input: 180_030,
                output: 3540,
                cache_read: 0,
                cache_write: 3000,
                cache_write_1h: 0,
                compactions: 1,
            })
        );
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
        // Reported as a compaction: the prompt that was summarized, and the
        // prompt the model then answered from.
        assert_eq!(
            response.compaction,
            Some(ProviderCompaction {
                tokens_before: Some(180_000),
                tokens_after: Some(3030),
            })
        );

        // Replayed as received, after the history it summarizes.
        let assistant = ChatMessage::assistant("continuing").with_provider_blocks(Some(blocks));
        let body = body_for(vec![ChatMessage::user("task"), assistant], Vec::new());
        assert_eq!(
            body["messages"][1]["content"][0],
            json!({"type": "compaction", "content": "<summary>state</summary>"})
        );
    }

    #[tokio::test]
    async fn an_empty_summary_switches_to_the_no_tools_prompt() {
        let mut events = vec![start()];
        events.extend(compaction_block(0, Value::Null));
        events.extend(text_block(1, "x"));
        events.extend(stop("end_turn"));
        let (base_url, server) = serve_once("text/event-stream", sse(&events));
        let mut adapter =
            AnthropicAdapter::new(base_url, "m", None).with_options(compacting(100_000));
        let request = ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new());
        assert!(
            adapter.body(&request)["context_management"]["edits"][0]
                .get("instructions")
                .is_none()
        );
        let response = adapter
            .chat_stream(request.clone(), &mut |_| {})
            .await
            .unwrap();
        server.join().unwrap();
        // Nothing was compacted, so no compaction is reported; the block
        // is still counted.
        assert_eq!(response.compaction, None);
        assert_eq!(response.usage.map(|usage| usage.compactions), Some(1));
        // Stored, so later requests know the summary failed.
        let stored = response.provider_blocks.unwrap();
        assert_eq!(
            stored.blocks[0],
            json!({"type": "compaction", "content": null})
        );
        // The next request, from a new adapter as the daemon builds one each
        // turn, reads the failure from the history.
        let failed = ChatRequest::new(
            vec![
                ChatMessage::user("hello"),
                ChatMessage::assistant("x").with_provider_blocks(Some(stored)),
                ChatMessage::user("again"),
            ],
            Vec::new(),
        );
        let fresh = AnthropicAdapter::new("https://api.anthropic.com", "m", None)
            .with_options(compacting(100_000));
        assert_eq!(
            fresh.body(&failed)["context_management"]["edits"][0]["instructions"],
            NO_TOOLS_SUMMARY_PROMPT
        );
        // A later compaction that summarized clears it.
        let mut recovered = failed.clone();
        recovered
            .messages
            .push(compacted_assistant(json!("<summary>s</summary>")));
        assert!(
            fresh.body(&recovered)["context_management"]["edits"][0]
                .get("instructions")
                .is_none()
        );
        // A prompt the profile set is kept.
        let own = AnthropicAdapter::new("https://api.anthropic.com", "m", None).with_options(
            AnthropicOptions {
                compaction: Some(Compaction {
                    at_tokens: 100_000,
                    instructions: Some("mine".into()),
                }),
                ..AnthropicOptions::default()
            },
        );
        assert_eq!(
            own.body(&failed)["context_management"]["edits"][0]["instructions"],
            "mine"
        );
    }

    #[tokio::test]
    async fn compaction_usage_takes_the_one_hour_writes_from_the_right_step() {
        // The usage a live compacting response reported: `message_start`
        // carries the compaction step, all one-hour writes; `message_delta`
        // carries the message step, 5-minute writes, with no breakdown at
        // the top level.
        let step =
            |kind: &str, input: u64, output: u64, read: u64, write: u64, five: u64, hour: u64| {
                json!({"type": kind, "input_tokens": input, "output_tokens": output,
                "cache_read_input_tokens": read, "cache_creation_input_tokens": write,
                "cache_creation": {"ephemeral_5m_input_tokens": five,
                    "ephemeral_1h_input_tokens": hour}})
            };
        let mut events = vec![json!({"type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [],
            "usage": {"input_tokens": 46, "output_tokens": 322,
                "cache_read_input_tokens": 47828, "cache_creation_input_tokens": 22919,
                "cache_creation": {"ephemeral_5m_input_tokens": 0,
                    "ephemeral_1h_input_tokens": 22919}}}})];
        events.extend(compaction_block(0, json!("<summary>s</summary>")));
        events.extend(text_block(1, "done"));
        events.push(
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"input_tokens": 2, "output_tokens": 69,
                "cache_read_input_tokens": 1813, "cache_creation_input_tokens": 455,
                "iterations": [step("compaction", 46, 322, 47828, 22919, 0, 22919),
                    step("message", 2, 69, 1813, 455, 455, 0)]}}),
        );
        events.push(json!({"type": "message_stop"}));
        let response = stream(sse(&events)).await.unwrap();
        assert_eq!(
            response.usage,
            Some(TokenUsage {
                input: 48,
                output: 391,
                cache_read: 49641,
                cache_write: 23374,
                cache_write_1h: 22919,
                compactions: 1,
            })
        );
    }

    #[tokio::test]
    async fn compaction_usage_does_not_depend_on_event_order_or_cache_fields() {
        // `iterations` arrives on an early delta whose entries carry no cache
        // fields; a later delta without it updates the message step's counts.
        let mut events = vec![start()];
        events.extend(compaction_block(0, json!("<summary>s</summary>")));
        events.extend(text_block(1, "done"));
        events.push(json!({"type": "message_delta", "delta": {},
        "usage": {"input_tokens": 30, "output_tokens": 10,
            "cache_read_input_tokens": 500, "cache_creation_input_tokens": 0,
            "iterations": [
                {"type": "compaction", "input_tokens": 1000, "output_tokens": 200},
                {"type": "message", "input_tokens": 30, "output_tokens": 10},
            ]}}));
        events.push(
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 40}}),
        );
        events.push(json!({"type": "message_stop"}));
        let response = stream(sse(&events)).await.unwrap();
        assert_eq!(
            response.usage,
            Some(TokenUsage {
                input: 1030,
                output: 240,
                cache_read: 500,
                cache_write: 0,
                cache_write_1h: 0,
                compactions: 1,
            })
        );
    }
}
