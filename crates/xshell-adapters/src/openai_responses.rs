//! OpenAI's Responses API.
//!
//! Chat Completions returns a reasoning model's answer and tool calls but
//! not its reasoning, so each step of a tool loop starts without what the
//! model worked out in the step before. The Responses API returns the
//! reasoning as items that can be sent back, and this adapter does that
//! without keeping anything on the server (`store: false`): each reasoning
//! item arrives encrypted, is stored with the assistant message it came
//! with, and is sent again with that message.
//!
//! The items of one response are stored together and in the order the model
//! produced them, because a reasoning item is only accepted back with the
//! items that followed it. They are sent again only to the model that wrote
//! them. A message without stored items, or one whose items another
//! provider or model wrote, is sent as its text and tool calls.

use crate::credential::Credentials;
use crate::images::{Laid, lay_out};
use crate::{AgentAdapter, CredentialRefreshed, CredentialSource, FailedResponse, stream_lines};
use async_trait::async_trait;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use xshell_core::{
    AdapterError, AgentDescriptor, AgentEvent, AssistantResponse, ChatMessage, ChatRequest,
    MessageRole, ProviderBlocks, ThinkLevel, TokenUsage, ToolCall, ToolDefinition,
};

/// The name stored items carry, so that only this adapter sends them back.
const PROVIDER: &str = "openai-responses";

/// The most output items one response may hold. A response holds a few:
/// reasoning, a message, and its tool calls.
const MAX_OUTPUT_ITEMS: usize = crate::MAX_TOOL_CALLS * 2 + 16;

pub struct OpenAiResponsesAdapter {
    client: Client,
    base_url: String,
    model: String,
    credentials: Credentials,
    vision: bool,
    max_images: Option<usize>,
    /// The most tokens one response may produce, reasoning included, sent
    /// as `max_output_tokens`. `None` sends nothing.
    max_output_tokens: Option<u32>,
    /// `reasoning.effort`.
    reasoning_effort: Option<String>,
    /// `reasoning.summary`: ask for a summary of the reasoning, which is
    /// what the user is shown of it.
    reasoning_summary: Option<String>,
    /// How hard the model thinks: the `reasoning.effort` when
    /// `reasoning_effort` is unset; off sends none.
    think: Option<ThinkLevel>,
    /// What arrived of the last response, when it failed after it began.
    failed: Option<FailedResponse>,
}

impl OpenAiResponsesAdapter {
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
            max_output_tokens: None,
            reasoning_effort: None,
            reasoning_summary: None,
            think: None,
            failed: None,
        }
    }

    /// Take the credential from `source` instead of a fixed key, so it can
    /// be replaced when it expires or the endpoint rejects it.
    pub fn with_credential_source(mut self, source: Arc<dyn CredentialSource>) -> Self {
        self.credentials = Credentials::source(source);
        self
    }

    /// Send images to the model. Without this, images are replaced by text
    /// placeholders.
    pub fn with_vision(mut self, vision: bool) -> Self {
        self.vision = vision;
        self
    }

    /// Send at most this many of the most recent images as images.
    pub fn with_max_images(mut self, max_images: Option<usize>) -> Self {
        self.max_images = max_images;
        self
    }

    /// Ask for at most this many output tokens per response.
    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<u32>) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }

    /// Ask the model to reason this much.
    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Ask for a summary of the reasoning ("auto", "concise" or "detailed").
    pub fn with_reasoning_summary(mut self, summary: Option<String>) -> Self {
        self.reasoning_summary = summary;
        self
    }

    /// Ask the model to think this hard: the level is the reasoning effort,
    /// unless [`Self::with_reasoning_effort`] set one, which wins.
    pub fn with_think(mut self, think: Option<ThinkLevel>) -> Self {
        self.think = think;
        self
    }

    fn endpoint(&self) -> String {
        let root = self.base_url.strip_suffix("/v1").unwrap_or(&self.base_url);
        format!("{root}/v1/responses")
    }

    fn body(&self, laid: &[Laid<'_>], tools: &[ToolDefinition]) -> Value {
        let mut body = json!({
            "model": self.model,
            "input": input_items(laid, &self.model),
            "stream": true,
            // Nothing is kept on the server: the conversation is xshell's,
            // and every request carries all of it.
            "store": false,
            // Without stored responses a reasoning item can only come back
            // as its encrypted content.
            "include": ["reasoning.encrypted_content"],
        });
        if !tools.is_empty() {
            body["tools"] = tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                        // Strict mode takes only schemas whose every
                        // property is required, which xshell's are not.
                        "strict": false,
                    })
                })
                .collect();
        }
        let mut reasoning = serde_json::Map::new();
        let effort = self
            .reasoning_effort
            .as_deref()
            .or_else(|| self.think.and_then(ThinkLevel::effort));
        if let Some(effort) = effort {
            reasoning.insert("effort".into(), json!(effort));
        }
        if let Some(summary) = &self.reasoning_summary {
            reasoning.insert("summary".into(), json!(summary));
        }
        if !reasoning.is_empty() {
            body["reasoning"] = Value::Object(reasoning);
        }
        if let Some(limit) = self.max_output_tokens {
            body["max_output_tokens"] = json!(limit);
        }
        body
    }
}

/// The conversation as Responses input items.
fn input_items(laid: &[Laid<'_>], model: &str) -> Vec<Value> {
    let mut items = Vec::with_capacity(laid.len());
    for message in laid {
        let Some(source) = message.source else {
            // Images that could not travel on their own message.
            items.push(json!({"role": "user", "content": user_content(message)}));
            continue;
        };
        match source.role {
            MessageRole::System => {
                items.push(json!({"role": "system", "content": message.content}));
            }
            MessageRole::User => {
                items.push(json!({"role": "user", "content": user_content(message)}));
            }
            MessageRole::Assistant => match replayable(source, model) {
                Some(stored) => items.extend(stored.iter().cloned()),
                None => {
                    if !message.content.is_empty() {
                        items.push(json!({"role": "assistant", "content": message.content}));
                    }
                    items.extend(source.tool_calls.iter().map(|call| {
                        json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.name,
                            "arguments": serde_json::to_string(&call.arguments)
                                .expect("JSON values always serialize"),
                        })
                    }));
                }
            },
            MessageRole::Tool => match &source.tool_call_id {
                Some(call_id) => items.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": message.content,
                })),
                // A result that names no call cannot be sent as one. It is
                // still part of the conversation, so the model is given it
                // as text.
                None => items.push(json!({
                    "role": "user",
                    "content": format!(
                        "Result of the {} tool:\n{}",
                        source.tool_name.as_deref().unwrap_or("previous"),
                        message.content
                    ),
                })),
            },
        }
    }
    items
}

/// A user message's content: its text, or its text and its images.
fn user_content(message: &Laid<'_>) -> Value {
    if message.images.is_empty() {
        return json!(message.content);
    }
    let mut parts = vec![json!({"type": "input_text", "text": message.content})];
    parts.extend(
        message
            .images
            .iter()
            .map(|image| json!({"type": "input_image", "image_url": image.data_url()})),
    );
    Value::Array(parts)
}

/// The stored items to send for an assistant message, when this provider
/// and this model wrote them and they still describe the message.
///
/// Encrypted reasoning is for the model that produced it. And the stored
/// tool calls must be the message's own, in order: the results that follow
/// answer the message's calls by id, so stored items that named other calls
/// would leave results without a call. Otherwise the message is sent as its
/// text and tool calls, which loses only the reasoning.
fn replayable<'a>(message: &'a ChatMessage, model: &str) -> Option<&'a Vec<Value>> {
    let stored = message.provider_blocks.as_ref()?;
    (stored.provider == PROVIDER && stored.model == model).then_some(())?;
    let items = stored.blocks.as_array().filter(|items| !items.is_empty())?;
    let stored_calls = items
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| (item["call_id"].as_str(), item["name"].as_str()));
    let calls = message
        .tool_calls
        .iter()
        .map(|call| (Some(call.id.as_str()), Some(call.name.as_str())));
    stored_calls.eq(calls).then_some(items)
}

/// How the provider ended a response.
enum Terminal {
    Completed,
    /// Stopped early, with the provider's reason.
    Incomplete(Option<String>),
}

/// What has arrived of one streamed response.
#[derive(Default)]
struct Received {
    /// Answer text as it streamed. The finished items are what is kept;
    /// this is used only if none carried the text.
    text: String,
    /// The reasoning summary, for display.
    summary: String,
    /// Finished output items, by their position in the response.
    items: BTreeMap<u64, Value>,
    argument_bytes: usize,
    terminal: Option<Terminal>,
    /// Output items from the final event, for a server that sends them only
    /// there.
    final_output: Vec<Value>,
    /// The reasoning tokens the final event reported: what the response's
    /// encrypted reasoning costs when it is sent back.
    reasoning_tokens: Option<u64>,
}

impl Received {
    fn event(
        &mut self,
        event: Value,
        usage: &mut Option<TokenUsage>,
        events: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<(), AdapterError> {
        if self.terminal.is_some() {
            // Nothing follows the end of a response. An item that did could
            // add a tool call to a response already taken as complete.
            return Err(AdapterError::InvalidResponse(
                "the agent endpoint sent data after the end of its response".into(),
            ));
        }
        match event["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(delta) = event["delta"].as_str() {
                    self.text.push_str(delta);
                    events(AgentEvent::TextDelta(delta.to_owned()));
                }
            }
            "response.reasoning_summary_part.added" if !self.summary.is_empty() => {
                self.summary.push_str("\n\n");
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = event["delta"].as_str() {
                    self.summary.push_str(delta);
                }
            }
            "response.function_call_arguments.delta" => {
                let size = event["delta"].as_str().map_or(0, str::len);
                self.count_arguments(size)?;
            }
            "response.output_item.done" => {
                let index = event["output_index"].as_u64().ok_or_else(|| {
                    AdapterError::InvalidResponse(
                        "the agent endpoint finished an output item without its position".into(),
                    )
                })?;
                if self.items.len() >= MAX_OUTPUT_ITEMS {
                    return Err(AdapterError::InvalidResponse(format!(
                        "the agent endpoint returned more than {MAX_OUTPUT_ITEMS} output items"
                    )));
                }
                if self.items.insert(index, event["item"].clone()).is_some() {
                    return Err(AdapterError::InvalidResponse(format!(
                        "the agent endpoint finished output item {index} twice"
                    )));
                }
            }
            "response.completed" => {
                self.finish(&event["response"], usage, Terminal::Completed);
            }
            "response.incomplete" => {
                let reason = event["response"]["incomplete_details"]["reason"]
                    .as_str()
                    .map(str::to_owned);
                self.finish(&event["response"], usage, Terminal::Incomplete(reason));
            }
            "response.failed" => {
                if let Some(reported) = responses_usage(&event["response"]["usage"]) {
                    *usage = Some(reported);
                }
                return Err(crate::stream_error(&event["response"]["error"]));
            }
            "error" => {
                // Newer streams put the fields on the event; older ones
                // nest them under `error`.
                let error = match &event["error"] {
                    Value::Null => &event,
                    nested => nested,
                };
                return Err(crate::stream_error(error));
            }
            _ => {}
        }
        Ok(())
    }

    fn count_arguments(&mut self, size: usize) -> Result<(), AdapterError> {
        self.argument_bytes = self
            .argument_bytes
            .checked_add(size)
            .filter(|total| *total <= crate::MAX_TOOL_ARGUMENT_BYTES)
            .ok_or_else(|| {
                AdapterError::InvalidResponse(format!(
                    "streamed tool arguments exceed {} bytes",
                    crate::MAX_TOOL_ARGUMENT_BYTES
                ))
            })?;
        Ok(())
    }

    fn finish(&mut self, response: &Value, usage: &mut Option<TokenUsage>, terminal: Terminal) {
        if let Some(reported) = responses_usage(&response["usage"]) {
            *usage = Some(reported);
        }
        if let Some(output) = response["output"].as_array() {
            self.final_output = output.clone();
        }
        self.reasoning_tokens =
            response["usage"]["output_tokens_details"]["reasoning_tokens"].as_u64();
        self.terminal = Some(terminal);
    }

    /// The response, once the stream has ended.
    fn into_response(
        self,
        model: &str,
        usage: Option<TokenUsage>,
    ) -> Result<AssistantResponse, AdapterError> {
        let Some(terminal) = self.terminal else {
            // The stream ended without the event that finishes a response,
            // as when the connection is dropped. What arrived may be part
            // of an answer or of a tool call.
            return Err(AdapterError::Interrupted(
                "the response stream ended before the provider finished it".into(),
            ));
        };
        let items: Vec<Value> = if self.items.is_empty() {
            self.final_output
        } else {
            self.items.into_values().collect()
        };
        if items.len() > MAX_OUTPUT_ITEMS {
            return Err(AdapterError::InvalidResponse(format!(
                "the agent endpoint returned more than {MAX_OUTPUT_ITEMS} output items"
            )));
        }

        let calls: Vec<&Value> = items
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        if calls.len() > crate::MAX_TOOL_CALLS {
            return Err(AdapterError::InvalidResponse(format!(
                "the agent endpoint returned more than {} tool calls",
                crate::MAX_TOOL_CALLS
            )));
        }
        let finish_reason = match &terminal {
            Terminal::Completed if calls.is_empty() => "stop".to_owned(),
            Terminal::Completed => "tool_calls".to_owned(),
            Terminal::Incomplete(reason) => match reason.as_deref() {
                Some("max_output_tokens") => "length".to_owned(),
                Some(other) => other.to_owned(),
                None => "incomplete".to_owned(),
            },
        };
        // A response the provider stopped early may hold a call whose
        // arguments are cut short, so none of its calls run.
        crate::require_dispatchable(true, Some(&finish_reason), calls.len())?;

        let mut argument_bytes = 0_usize;
        let tool_calls = calls
            .iter()
            .map(|item| {
                let name = item["name"].as_str().unwrap_or_default();
                if name.is_empty() {
                    return Err(AdapterError::InvalidResponse(
                        "a tool call has no function name".into(),
                    ));
                }
                let id = item["call_id"].as_str().unwrap_or_default();
                if id.is_empty() {
                    return Err(AdapterError::InvalidResponse(format!(
                        "the {name} tool call has no call id"
                    )));
                }
                if item["status"].as_str().is_some_and(|status| status != "completed") {
                    return Err(AdapterError::InvalidResponse(format!(
                        "the {name} tool call was not finished; no tool call of the response was run"
                    )));
                }
                let arguments = item["arguments"].as_str().unwrap_or_default();
                argument_bytes = argument_bytes
                    .checked_add(arguments.len())
                    .filter(|total| *total <= crate::MAX_TOOL_ARGUMENT_BYTES)
                    .ok_or_else(|| {
                        AdapterError::InvalidResponse(format!(
                            "tool arguments exceed {} bytes",
                            crate::MAX_TOOL_ARGUMENT_BYTES
                        ))
                    })?;
                let arguments = if arguments.trim().is_empty() {
                    Value::Object(Default::default())
                } else {
                    serde_json::from_str(arguments).map_err(|error| {
                        AdapterError::InvalidToolArguments {
                            tool: name.to_owned(),
                            detail: error.to_string(),
                        }
                    })?
                };
                Ok(ToolCall {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    arguments,
                })
            })
            .collect::<Result<Vec<_>, AdapterError>>()?;

        let finished_text = items
            .iter()
            .filter(|item| item["type"] == "message")
            .flat_map(|item| item["content"].as_array().into_iter().flatten())
            .filter_map(|part| part["text"].as_str().or(part["refusal"].as_str()))
            .collect::<String>();
        let content = if finished_text.is_empty() {
            self.text
        } else {
            finished_text
        };

        // Only a finished response is worth sending back, and only when it
        // holds reasoning that can be: a reasoning item without its
        // encrypted content names something the server did not keep.
        let stored: Vec<Value> = items
            .into_iter()
            .filter(|item| match item["type"].as_str() {
                Some("reasoning") => item["encrypted_content"]
                    .as_str()
                    .is_some_and(|content| !content.is_empty()),
                Some("message" | "function_call") => true,
                _ => false,
            })
            .collect();
        let provider_blocks = (matches!(terminal, Terminal::Completed)
            && stored.iter().any(|item| item["type"] == "reasoning"))
        .then(|| ProviderBlocks {
            provider: PROVIDER.to_owned(),
            model: model.to_owned(),
            blocks: Value::Array(stored),
            // History budgets weigh the encrypted reasoning by these tokens,
            // not by the size of its base64.
            encrypted_tokens: self.reasoning_tokens,
        });

        Ok(AssistantResponse {
            content,
            tool_calls,
            reasoning: Some(self.summary).filter(|text| !text.is_empty()),
            finish_reason: Some(finish_reason),
            provider_blocks,
            usage,
            compaction: None,
        })
    }
}

/// Token counts from a Responses `usage` object. Cached input tokens count
/// as cache reads and not as input; output includes reasoning.
fn responses_usage(usage: &Value) -> Option<TokenUsage> {
    let (input, output) = (
        usage["input_tokens"].as_u64(),
        usage["output_tokens"].as_u64(),
    );
    if input.is_none() && output.is_none() {
        return None;
    }
    let input = input.unwrap_or(0);
    let cached = usage["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0)
        .min(input);
    Some(TokenUsage {
        input: input - cached,
        output: output.unwrap_or(0),
        cache_read: cached,
        cache_write: 0,
        cache_write_1h: 0,
        compactions: 0,
    })
}

#[async_trait]
impl AgentAdapter for OpenAiResponsesAdapter {
    fn descriptor(&self) -> AgentDescriptor {
        AgentDescriptor {
            id: PROVIDER.into(),
            display_name: "OpenAI Responses API".into(),
            model: self.model.clone(),
            capabilities: ["chat", "streaming", "tool_calls", "reasoning_replay"]
                .into_iter()
                .chain(self.vision.then_some("vision"))
                .map(String::from)
                .collect(),
        }
    }

    fn accepts_images(&self) -> bool {
        self.vision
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
        let messages = request.messages_with_context();
        let laid = lay_out(&messages, &request.images, self.vision, self.max_images);
        let body = self.body(&laid, &request.tools);
        if self.credentials.is_some() {
            crate::check_credential_endpoint(&self.base_url)?;
        }
        let mut credential = self.credentials.current().await?;
        let mut replaced = false;
        let response = loop {
            let mut builder = self.client.post(self.endpoint()).json(&body);
            if let Some(credential) = &credential {
                builder = builder.bearer_auth(credential);
            }
            let response = crate::send_with_retry(builder).await?;
            // A rejected credential is replaced once, if its source has
            // another; a second 401 is the endpoint's answer.
            if response.status().as_u16() == 401
                && !replaced
                && let Some(rejected) = &credential
                && let Some(next) = self.credentials.after_rejection(rejected).await?
            {
                credential = Some(next);
                replaced = true;
                continue;
            }
            break response;
        };

        // Outside the block that can fail, so a response that began and
        // then failed still says what the provider reported for it.
        let mut usage = None;
        let mut began = false;
        let result = async {
            let mut received = Received::default();
            stream_lines(response, |line| {
                let Some(data) = line.trim().strip_prefix("data:") else {
                    return Ok(());
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    return Ok(());
                }
                began = true;
                let event: Value = serde_json::from_str(data)
                    .map_err(|error| AdapterError::InvalidResponse(error.to_string()))?;
                received.event(event, &mut usage, events)
            })
            .await?;
            received.into_response(&self.model, usage)
        }
        .await;
        if result.is_err() && began {
            self.failed = Some(FailedResponse { usage });
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::serve_once;
    use xshell_core::ImageRef;

    /// A stream of the given events, as the API frames them.
    fn stream(events: &[Value]) -> String {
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

    fn done(index: u64, item: Value) -> Value {
        json!({"type": "response.output_item.done", "output_index": index, "item": item})
    }

    fn reasoning_item() -> Value {
        json!({
            "id": "rs_1",
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "Read the file first."}],
            "encrypted_content": "gAAAA-opaque",
        })
    }

    fn call_item() -> Value {
        json!({
            "id": "fc_1",
            "type": "function_call",
            "status": "completed",
            "call_id": "call_1",
            "name": "read_file",
            "arguments": "{\"path\":\"README.md\"}",
        })
    }

    fn message_item(text: &str) -> Value {
        json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}],
        })
    }

    fn completed(usage: Value) -> Value {
        json!({"type": "response.completed", "response": {"status": "completed", "usage": usage}})
    }

    async fn run(body: String) -> (Result<AssistantResponse, AdapterError>, String) {
        let (base_url, server) = serve_once("text/event-stream", body);
        let mut adapter = OpenAiResponsesAdapter::new(base_url, "gpt-test", None);
        let mut deltas = String::new();
        let result = adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |event| match event {
                    AgentEvent::TextDelta(delta) => deltas.push_str(&delta),
                },
            )
            .await;
        server.join().unwrap();
        (result, deltas)
    }

    fn tool() -> ToolDefinition {
        ToolDefinition {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "max_bytes": {"type": "integer"}},
                "required": ["path"],
            }),
        }
    }

    #[test]
    fn the_endpoint_is_the_responses_path_with_or_without_v1() {
        for base in ["https://api.openai.com", "https://api.openai.com/v1/"] {
            assert_eq!(
                OpenAiResponsesAdapter::new(base, "m", None).endpoint(),
                "https://api.openai.com/v1/responses"
            );
        }
    }

    #[test]
    fn a_think_level_is_the_reasoning_effort() {
        let reasoning = |effort: Option<&str>, think: Option<ThinkLevel>| {
            let adapter = OpenAiResponsesAdapter::new("https://api.openai.com", "m", None)
                .with_reasoning_effort(effort.map(str::to_owned))
                .with_think(think);
            adapter.body(&[], &[]).get("reasoning").cloned()
        };
        assert_eq!(
            reasoning(None, Some(ThinkLevel::High)),
            Some(json!({"effort": "high"}))
        );
        assert_eq!(reasoning(None, Some(ThinkLevel::Off)), None);
        assert_eq!(reasoning(None, None), None);
        assert_eq!(
            reasoning(Some("low"), Some(ThinkLevel::Xhigh)),
            Some(json!({"effort": "low"}))
        );
    }

    #[tokio::test]
    async fn the_request_keeps_nothing_on_the_server_and_asks_for_encrypted_reasoning() {
        let body = stream(&[done(0, message_item("ok")), completed(json!({}))]);
        let (base_url, server) = serve_once("text/event-stream", body);
        let mut adapter = OpenAiResponsesAdapter::new(base_url, "gpt-test", None)
            .with_max_output_tokens(Some(4096))
            .with_reasoning_effort(Some("high".into()))
            .with_reasoning_summary(Some("auto".into()));
        adapter
            .chat_stream(
                ChatRequest::new(
                    vec![ChatMessage::system("be brief"), ChatMessage::user("hello")],
                    vec![tool()],
                ),
                &mut |_| {},
            )
            .await
            .unwrap();
        let sent: Value = serde_json::from_str(&server.join().unwrap()).unwrap();
        assert_eq!(sent["model"], "gpt-test");
        assert_eq!(sent["stream"], true);
        assert_eq!(sent["store"], false);
        assert_eq!(sent["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(
            sent["reasoning"],
            json!({"effort": "high", "summary": "auto"})
        );
        assert_eq!(sent["max_output_tokens"], 4096);
        assert_eq!(
            sent["input"],
            json!([
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "hello"},
            ])
        );
        // Not strict: the schema has a property that is not required.
        assert_eq!(
            sent["tools"],
            json!([{
                "type": "function",
                "name": "read_file",
                "description": "Read a file",
                "parameters": tool().parameters,
                "strict": false,
            }])
        );
    }

    #[tokio::test]
    async fn settings_left_unset_are_not_sent() {
        let body = stream(&[done(0, message_item("ok")), completed(json!({}))]);
        let (base_url, server) = serve_once("text/event-stream", body);
        let mut adapter = OpenAiResponsesAdapter::new(base_url, "gpt-test", None);
        adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await
            .unwrap();
        let sent: Value = serde_json::from_str(&server.join().unwrap()).unwrap();
        let sent = sent.as_object().unwrap();
        for absent in ["reasoning", "max_output_tokens", "tools"] {
            assert!(!sent.contains_key(absent), "{absent}");
        }
    }

    #[tokio::test]
    async fn a_response_with_reasoning_and_a_call_is_read_and_its_items_stored_in_order() {
        let body = stream(&[
            json!({"type": "response.created", "response": {"status": "in_progress"}}),
            json!({"type": "response.reasoning_summary_part.added", "summary_index": 0}),
            json!({"type": "response.reasoning_summary_text.delta", "delta": "Read the "}),
            json!({"type": "response.reasoning_summary_text.delta", "delta": "file first."}),
            done(0, reasoning_item()),
            json!({"type": "response.output_text.delta", "delta": "Looking "}),
            json!({"type": "response.output_text.delta", "delta": "now."}),
            done(1, message_item("Looking now.")),
            json!({"type": "response.function_call_arguments.delta", "delta": "{\"path\":"}),
            json!({"type": "response.function_call_arguments.delta", "delta": "\"README.md\"}"}),
            done(2, call_item()),
            completed(json!({
                "input_tokens": 100,
                "input_tokens_details": {"cached_tokens": 60},
                "output_tokens": 30,
                "output_tokens_details": {"reasoning_tokens": 20},
            })),
        ]);
        let (result, deltas) = run(body).await;
        let response = result.unwrap();
        assert_eq!(deltas, "Looking now.");
        assert_eq!(response.content, "Looking now.");
        assert_eq!(response.reasoning.as_deref(), Some("Read the file first."));
        assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "call_1");
        assert_eq!(response.tool_calls[0].name, "read_file");
        assert_eq!(
            response.tool_calls[0].arguments,
            json!({"path": "README.md"})
        );
        // Cached input is a cache read, not input; output includes reasoning.
        let usage = response.usage.unwrap();
        assert_eq!((usage.input, usage.cache_read, usage.output), (40, 60, 30));
        let stored = response.provider_blocks.unwrap();
        assert_eq!(stored.provider, "openai-responses");
        assert_eq!(stored.model, "gpt-test");
        // The reasoning's token cost is kept for history budgets.
        assert_eq!(stored.encrypted_tokens, Some(20));
        assert_eq!(
            stored.blocks,
            json!([reasoning_item(), message_item("Looking now."), call_item()])
        );
    }

    #[tokio::test]
    async fn a_plain_answer_stores_nothing() {
        let body = stream(&[done(0, message_item("hello")), completed(json!({}))]);
        let response = run(body).await.0.unwrap();
        assert_eq!(response.content, "hello");
        assert_eq!(response.finish_reason.as_deref(), Some("stop"));
        assert!(response.provider_blocks.is_none());
        assert!(response.reasoning.is_none());
    }

    #[tokio::test]
    async fn reasoning_without_its_encrypted_content_is_not_stored() {
        let mut bare = reasoning_item();
        bare.as_object_mut().unwrap().remove("encrypted_content");
        let body = stream(&[done(0, bare), done(1, call_item()), completed(json!({}))]);
        let response = run(body).await.0.unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert!(response.provider_blocks.is_none());
    }

    #[tokio::test]
    async fn items_sent_only_in_the_final_event_are_read() {
        let body = stream(&[json!({
            "type": "response.completed",
            "response": {"output": [reasoning_item(), call_item()]},
        })]);
        let response = run(body).await.0.unwrap();
        assert_eq!(response.tool_calls[0].name, "read_file");
        // No usage reported: the budget falls back to the blob's own bytes.
        assert_eq!(response.provider_blocks.unwrap().encrypted_tokens, None);
    }

    /// The assistant message `response` becomes in the history.
    fn assistant(blocks: Option<ProviderBlocks>) -> ChatMessage {
        let call = ToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "README.md"}),
        };
        ChatMessage::assistant_with_tools("Looking now.", vec![call]).with_provider_blocks(blocks)
    }

    fn stored(provider: &str, model: &str, blocks: Value) -> Option<ProviderBlocks> {
        Some(ProviderBlocks {
            provider: provider.into(),
            model: model.into(),
            blocks,
            encrypted_tokens: None,
        })
    }

    fn sent_for(message: ChatMessage) -> Value {
        let call = message.tool_calls[0].clone();
        let messages = vec![
            ChatMessage::user("hello"),
            message,
            ChatMessage::tool_result(&call, "# xshell"),
        ];
        let laid = lay_out(&messages, &Default::default(), false, None);
        Value::Array(input_items(&laid, "gpt-test"))
    }

    #[test]
    fn stored_items_are_sent_back_as_they_arrived_followed_by_the_result() {
        let items = json!([reasoning_item(), message_item("Looking now."), call_item()]);
        let sent = sent_for(assistant(stored("openai-responses", "gpt-test", items)));
        assert_eq!(
            sent,
            json!([
                {"role": "user", "content": "hello"},
                reasoning_item(),
                message_item("Looking now."),
                call_item(),
                {"type": "function_call_output", "call_id": "call_1", "output": "# xshell"},
            ])
        );
    }

    #[test]
    fn a_message_without_usable_stored_items_is_sent_as_text_and_calls() {
        let rebuilt = json!([
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "Looking now."},
            {
                "type": "function_call",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": "{\"path\":\"README.md\"}",
            },
            {"type": "function_call_output", "call_id": "call_1", "output": "# xshell"},
        ]);
        let items = || json!([reasoning_item(), message_item("Looking now."), call_item()]);
        let mut other_call = call_item();
        other_call["call_id"] = json!("call_9");
        for (case, blocks) in [
            ("nothing stored", None),
            ("another provider", stored("anthropic", "gpt-test", items())),
            (
                "another model",
                stored("openai-responses", "gpt-other", items()),
            ),
            (
                "calls that are not the message's",
                stored(
                    "openai-responses",
                    "gpt-test",
                    json!([reasoning_item(), other_call]),
                ),
            ),
            (
                "a call the message does not have",
                stored(
                    "openai-responses",
                    "gpt-test",
                    json!([reasoning_item(), call_item(), call_item()]),
                ),
            ),
            (
                "no items",
                stored("openai-responses", "gpt-test", json!([])),
            ),
        ] {
            assert_eq!(sent_for(assistant(blocks)), rebuilt, "{case}");
        }
    }

    #[test]
    fn images_travel_on_user_items_and_a_tools_images_follow_its_result() {
        let image = ImageRef::new(
            "a".repeat(64),
            xshell_core::ImageMediaType::Png,
            8,
            8,
            3,
            "plot.png",
        )
        .unwrap();
        let bytes: xshell_core::ImageBytes = [(
            image.sha256().to_owned(),
            std::sync::Arc::new(b"png".to_vec()),
        )]
        .into();
        let call = ToolCall {
            id: "call_1".into(),
            name: "view_image".into(),
            arguments: json!({}),
        };
        let messages = vec![
            ChatMessage::user("look").with_images([image.clone()]),
            ChatMessage::assistant_with_tools("", vec![call.clone()]),
            ChatMessage::tool_result(&call, "shown").with_images([image]),
        ];
        let laid = lay_out(&messages, &bytes, true, None);
        let sent = input_items(&laid, "gpt-test");
        let picture = json!({"type": "input_image", "image_url": "data:image/png;base64,cG5n"});
        assert_eq!(
            sent[0],
            json!({"role": "user", "content": [
                {"type": "input_text", "text": "look\n[image: plot.png, 8x8]"},
                picture,
            ]})
        );
        assert_eq!(sent[1]["type"], "function_call");
        assert_eq!(sent[2]["type"], "function_call_output");
        assert!(sent[2]["output"].is_string());
        assert_eq!(sent[3]["role"], "user");
        assert_eq!(sent[3]["content"][1], picture);
        assert_eq!(sent.len(), 4);
    }

    #[tokio::test]
    async fn a_response_cut_off_by_the_output_limit_runs_no_tool_call() {
        let mut cut = call_item();
        cut["status"] = json!("incomplete");
        cut["arguments"] = json!("{\"path\":\"READ");
        let incomplete = json!({
            "type": "response.incomplete",
            "response": {
                "incomplete_details": {"reason": "max_output_tokens"},
                "usage": {"input_tokens": 10, "output_tokens": 5},
            },
        });
        let (base_url, server) = serve_once(
            "text/event-stream",
            stream(&[done(0, cut), incomplete.clone()]),
        );
        let mut adapter = OpenAiResponsesAdapter::new(base_url, "gpt-test", None);
        let result = adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await;
        server.join().unwrap();
        assert!(
            matches!(result, Err(AdapterError::ToolCallCutOff { calls: 1, .. })),
            "{result:?}"
        );
        // The tokens the failed response used are still reported.
        assert_eq!(
            adapter
                .take_failed_response()
                .unwrap()
                .usage
                .unwrap()
                .output,
            5
        );

        // Without a call the text is returned, marked as cut off, and its
        // items are not kept for sending back.
        let body = stream(&[
            done(0, reasoning_item()),
            done(1, message_item("part")),
            incomplete,
        ]);
        let response = run(body).await.0.unwrap();
        assert_eq!(response.finish_reason.as_deref(), Some("length"));
        assert_eq!(response.content, "part");
        assert!(response.provider_blocks.is_none());
    }

    #[tokio::test]
    async fn a_filtered_response_runs_no_tool_call() {
        let body = stream(&[
            done(0, call_item()),
            json!({
                "type": "response.incomplete",
                "response": {"incomplete_details": {"reason": "content_filter"}},
            }),
        ]);
        let result = run(body).await.0;
        assert!(
            matches!(&result, Err(AdapterError::InvalidResponse(text)) if text.contains("content filter")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_stream_that_ends_without_its_final_event_is_interrupted() {
        for events in [
            vec![done(0, call_item())],
            vec![json!({"type": "response.output_text.delta", "delta": "half an ans"})],
        ] {
            let result = run(stream(&events)).await.0;
            assert!(
                matches!(result, Err(AdapterError::Interrupted(_))),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    async fn nothing_may_follow_the_end_of_a_response() {
        let body = stream(&[
            done(0, message_item("done")),
            completed(json!({})),
            done(1, call_item()),
        ]);
        let result = run(body).await.0;
        assert!(
            matches!(&result, Err(AdapterError::InvalidResponse(text)) if text.contains("after the end")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn an_output_position_finished_twice_is_refused() {
        let body = stream(&[
            done(0, call_item()),
            done(0, call_item()),
            completed(json!({})),
        ]);
        let result = run(body).await.0;
        assert!(
            matches!(&result, Err(AdapterError::InvalidResponse(text)) if text.contains("twice")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn malformed_calls_are_refused() {
        let with = |field: &str, value: Value| {
            let mut item = call_item();
            item[field] = value;
            stream(&[done(0, item), completed(json!({}))])
        };
        let result = run(with("arguments", json!("{\"path\":"))).await.0;
        assert!(
            matches!(&result, Err(AdapterError::InvalidToolArguments { tool, .. }) if tool == "read_file"),
            "{result:?}"
        );
        for (field, value) in [
            ("name", json!("")),
            ("call_id", json!("")),
            ("status", json!("incomplete")),
        ] {
            let result = run(with(field, value)).await.0;
            assert!(
                matches!(result, Err(AdapterError::InvalidResponse(_))),
                "{field}: {result:?}"
            );
        }
        // Arguments left empty are an empty object.
        let response = run(with("arguments", json!(""))).await.0.unwrap();
        assert_eq!(response.tool_calls[0].arguments, json!({}));
    }

    #[tokio::test]
    async fn oversized_tool_arguments_are_refused_while_they_stream() {
        let chunk = "x".repeat(crate::MAX_TOOL_ARGUMENT_BYTES / 2 + 1);
        let delta = json!({"type": "response.function_call_arguments.delta", "delta": chunk});
        let result = run(stream(&[delta.clone(), delta])).await.0;
        assert!(
            matches!(&result, Err(AdapterError::InvalidResponse(text)) if text.contains("exceed")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn provider_errors_in_the_stream_are_reported() {
        let overflow = json!({
            "type": "response.failed",
            "response": {"error": {
                "code": "context_length_exceeded",
                "message": "Your input exceeds the context window of this model.",
            }},
        });
        let result = run(stream(&[overflow])).await.0;
        assert!(
            matches!(result, Err(AdapterError::ContextOverflow { .. })),
            "{result:?}"
        );
        for event in [
            json!({"type": "error", "code": "server_error", "message": "try again"}),
            json!({"type": "error", "error": {"code": "server_error", "message": "try again"}}),
            json!({"type": "response.failed", "response": {"error": {"code": "server_error", "message": "try again"}}}),
        ] {
            let result = run(stream(&[event])).await.0;
            assert!(
                matches!(&result, Err(AdapterError::StreamError(text)) if text.contains("try again")),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_refusal_is_shown_as_the_answer() {
        let body = stream(&[
            json!({"type": "response.refusal.delta", "delta": "I can't help with that."}),
            done(
                0,
                json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "refusal", "refusal": "I can't help with that."}],
                }),
            ),
            completed(json!({})),
        ]);
        let (result, deltas) = run(body).await;
        assert_eq!(result.unwrap().content, "I can't help with that.");
        assert_eq!(deltas, "I can't help with that.");
    }
}
