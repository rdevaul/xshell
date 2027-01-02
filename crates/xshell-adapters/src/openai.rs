use crate::credential::Credentials;
use crate::images::{Laid, lay_out};
use crate::{AgentAdapter, CredentialRefreshed, CredentialSource, FailedResponse, stream_lines};
use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use xshell_core::{
    AdapterError, AgentDescriptor, AgentEvent, AssistantResponse, ChatRequest, ThinkLevel,
    TokenUsage, ToolCall, ToolDefinition,
};

pub struct OpenAiCompatibleAdapter {
    client: Client,
    base_url: String,
    model: String,
    credentials: Credentials,
    vision: bool,
    max_images: Option<usize>,
    /// The most tokens one response may produce (see [`OutputLimit`] for
    /// the field it is sent in). `None` sends nothing, so the server's own
    /// default applies.
    max_output_tokens: Option<u32>,
    /// How much the model reasons, sent as `reasoning_effort`.
    reasoning_effort: Option<String>,
    /// How hard the model thinks (see [`Self::with_think`]).
    think: Option<ThinkLevel>,
    /// What arrived of the last response, when it failed after it began.
    failed: Option<FailedResponse>,
}

impl OpenAiCompatibleAdapter {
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

    /// Send images to the model as image parts. Without this, images are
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

    /// Ask for at most this many output tokens per response. Without it the
    /// server's default applies, which can be small enough to cut off a
    /// reasoning model before it writes anything.
    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<u32>) -> Self {
        self.max_output_tokens = max_output_tokens;
        self
    }

    /// Ask the model to reason this much (`reasoning_effort`), for a model
    /// that takes the setting. Without it nothing is sent.
    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Ask the model to think this hard. A level is sent as
    /// `reasoning_effort` unless [`Self::with_reasoning_effort`] set one,
    /// which wins; off sends none. A server other than OpenAI's (vLLM, SGLang,
    /// LM Studio) is also sent `chat_template_kwargs.enable_thinking`, which
    /// is how a Qwen-style chat template turns thinking on and off. `None`
    /// sends nothing.
    pub fn with_think(mut self, think: Option<ThinkLevel>) -> Self {
        self.think = think;
        self
    }

    /// The `reasoning_effort` to send: the profile's own, else the think
    /// level's.
    #[cfg(test)]
    fn effort(&self) -> Option<&str> {
        effort(self.reasoning_effort.as_deref(), self.think)
    }

    /// The `chat_template_kwargs` to send, for a server that renders the
    /// chat template itself.
    fn template_kwargs(&self) -> Option<ChatTemplateKwargs> {
        let think = self.think?;
        (!crate::is_openai_host(&self.base_url)).then(|| ChatTemplateKwargs {
            enable_thinking: think.is_on(),
        })
    }

    /// Which field carries the output limit. OpenAI's reasoning models
    /// refuse `max_tokens` and take `max_completion_tokens`, which counts
    /// reasoning as well as the answer. Many other servers know only
    /// `max_tokens`, and one that ignores a field it does not know would
    /// leave the reply unlimited without saying so. The newer field is
    /// therefore used only where it is known to be read: at OpenAI's own
    /// API, and on a profile that sets a reasoning effort, which says the
    /// model is one of that kind.
    fn output_limit(&self) -> OutputLimit {
        let Some(limit) = self.max_output_tokens else {
            return OutputLimit::default();
        };
        if self.reasoning_effort.is_some() || crate::is_openai_host(&self.base_url) {
            OutputLimit {
                max_tokens: None,
                max_completion_tokens: Some(limit),
            }
        } else {
            OutputLimit {
                max_tokens: Some(limit),
                max_completion_tokens: None,
            }
        }
    }

    fn endpoint(&self) -> String {
        let root = self.base_url.strip_suffix("/v1").unwrap_or(&self.base_url);
        format!("{root}/v1/chat/completions")
    }
}

#[derive(Serialize)]
struct OpenAiRequest<'a> {
    model: &'a str,
    messages: Vec<OpenAiMessage<'a>>,
    tools: Vec<OpenAiToolDefinition<'a>>,
    stream: bool,
    /// Asks for a final chunk with the response's token counts. Without it
    /// most servers (vLLM, SGLang, llama.cpp, OpenAI) report none.
    stream_options: OpenAiStreamOptions,
    #[serde(flatten)]
    output_limit: OutputLimit,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<ChatTemplateKwargs>,
}

/// The `reasoning_effort` to send: `explicit` (the profile's own), else
/// the think level's; none for off.
fn effort(explicit: Option<&str>, think: Option<ThinkLevel>) -> Option<&str> {
    explicit.or_else(|| think.and_then(ThinkLevel::effort))
}

/// Arguments for the server's chat template (vLLM, SGLang).
#[derive(Serialize)]
struct ChatTemplateKwargs {
    enable_thinking: bool,
}

/// The output limit, in whichever of the two fields the endpoint reads.
#[derive(Default, Serialize)]
struct OutputLimit {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
}

#[derive(Serialize)]
struct OpenAiStreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct OpenAiMessage<'a> {
    role: String,
    content: OpenAiContent<'a>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<OpenAiToolCallRef<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    /// Prior reasoning, in the `reasoning_content` field used by vLLM,
    /// SGLang, llama.cpp, TabbyAPI and DeepSeek. Templates such as Qwen3.x
    /// re-render it; without it every earlier step looks like an empty
    /// `<think>` block to the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
}

/// A message's content: plain text, or text and image parts when it carries
/// images.
#[derive(Serialize)]
#[serde(untagged)]
enum OpenAiContent<'a> {
    Text(&'a str),
    Parts(Vec<OpenAiPart>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OpenAiPart {
    Text { text: String },
    ImageUrl { image_url: OpenAiImageUrl },
}

#[derive(Serialize)]
struct OpenAiImageUrl {
    url: String,
}

impl<'a> From<&'a Laid<'a>> for OpenAiMessage<'a> {
    fn from(laid: &'a Laid<'a>) -> Self {
        let content = if laid.images.is_empty() {
            OpenAiContent::Text(&laid.content)
        } else {
            let mut parts = vec![OpenAiPart::Text {
                text: laid.content.to_string(),
            }];
            parts.extend(laid.images.iter().map(|image| OpenAiPart::ImageUrl {
                image_url: OpenAiImageUrl {
                    url: image.data_url(),
                },
            }));
            OpenAiContent::Parts(parts)
        };
        let Some(message) = laid.source else {
            return Self {
                role: laid.role(),
                content,
                tool_calls: Vec::new(),
                tool_call_id: None,
                reasoning_content: None,
            };
        };
        Self {
            role: laid.role(),
            content,
            tool_calls: message
                .tool_calls
                .iter()
                .map(|call| OpenAiToolCallRef {
                    id: &call.id,
                    kind: "function",
                    function: OpenAiFunctionCallRef {
                        name: &call.name,
                        arguments: serde_json::to_string(&call.arguments)
                            .expect("JSON values always serialize"),
                    },
                })
                .collect(),
            tool_call_id: message.tool_call_id.as_deref(),
            reasoning_content: message.reasoning.as_deref(),
        }
    }
}

#[derive(Serialize)]
struct OpenAiToolCallRef<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: OpenAiFunctionCallRef<'a>,
}

#[derive(Serialize)]
struct OpenAiFunctionCallRef<'a> {
    name: &'a str,
    arguments: String,
}

#[derive(Serialize)]
struct OpenAiToolDefinition<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: &'a ToolDefinition,
}

#[derive(Deserialize)]
struct OpenAiChunk {
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
    /// An error the provider reports inside a successful stream.
    #[serde(default)]
    error: Option<Value>,
    /// Token counts, which some servers send in the last chunk.
    #[serde(default)]
    usage: Option<Value>,
}

#[derive(Deserialize)]
struct OpenAiChoice {
    /// xshell requests a single choice, so only index 0 is valid.
    #[serde(default)]
    index: usize,
    #[serde(default)]
    delta: OpenAiDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct OpenAiDelta {
    content: Option<String>,
    /// Reasoning streamed apart from the answer. `reasoning` is OpenRouter's
    /// spelling of the same thing.
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Vec<OpenAiToolCallDelta>,
}

#[derive(Deserialize)]
struct OpenAiToolCallDelta {
    index: usize,
    id: Option<String>,
    function: Option<OpenAiFunctionDelta>,
}

#[derive(Deserialize)]
struct OpenAiFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct ToolCallAccumulator {
    id: String,
    name: String,
    arguments: String,
}

#[async_trait]
impl AgentAdapter for OpenAiCompatibleAdapter {
    fn descriptor(&self) -> AgentDescriptor {
        AgentDescriptor {
            id: "openai-compatible".into(),
            display_name: "OpenAI-compatible endpoint".into(),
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
        let messages = laid.iter().map(OpenAiMessage::from).collect();
        let tools = request
            .tools
            .iter()
            .map(|function| OpenAiToolDefinition {
                kind: "function",
                function,
            })
            .collect();
        let body = OpenAiRequest {
            model: &self.model,
            messages,
            tools,
            stream: true,
            stream_options: OpenAiStreamOptions {
                include_usage: true,
            },
            output_limit: self.output_limit(),
            reasoning_effort: effort(self.reasoning_effort.as_deref(), self.think),
            chat_template_kwargs: self.template_kwargs(),
        };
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
            let mut content = String::new();
            let mut reasoning = String::new();
            let mut finish_reason = None;
            let mut saw_done = false;
            let mut partial_calls = BTreeMap::<usize, ToolCallAccumulator>::new();
            let mut tool_argument_bytes = 0_usize;
            stream_lines(response, |line| {
                let Some(data) = line.trim().strip_prefix("data:") else {
                    return Ok(());
                };
                let data = data.trim();
                if data == "[DONE]" {
                    saw_done = true;
                    return Ok(());
                }
                if data.is_empty() {
                    return Ok(());
                }
                if saw_done {
                    // Nothing follows the end marker. Data that does could
                    // add tool calls to a response already taken as complete
                    // (F26).
                    return Err(AdapterError::InvalidResponse(
                        "the agent endpoint sent data after the end of its response".into(),
                    ));
                }
                began = true;
                let chunk: OpenAiChunk = serde_json::from_str(data)
                    .map_err(|error| AdapterError::InvalidResponse(error.to_string()))?;
                if let Some(error) = &chunk.error {
                    return Err(crate::stream_error(error));
                }
                if let Some(reported) = chunk.usage.as_ref().and_then(openai_usage) {
                    usage = Some(reported);
                }
                for choice in chunk.choices {
                    if choice.index != 0 {
                        return Err(AdapterError::InvalidResponse(format!(
                            "the agent endpoint streamed choice {} although one was requested",
                            choice.index
                        )));
                    }
                    if finish_reason.is_some() && !choice.delta.tool_calls.is_empty() {
                        // The finish reason says the calls are whole. One
                        // given before the calls ended says nothing (F26).
                        return Err(AdapterError::InvalidResponse(
                            "the agent endpoint sent tool calls after it finished the response"
                                .into(),
                        ));
                    }
                    if choice.finish_reason.is_some() {
                        finish_reason = choice.finish_reason;
                    }
                    if let Some(delta) = choice.delta.reasoning_content.or(choice.delta.reasoning) {
                        reasoning.push_str(&delta);
                    }
                    if let Some(delta) = choice.delta.content {
                        content.push_str(&delta);
                        events(AgentEvent::TextDelta(delta));
                    }
                    for delta in choice.delta.tool_calls {
                        if !partial_calls.contains_key(&delta.index)
                            && partial_calls.len() >= crate::MAX_TOOL_CALLS
                        {
                            return Err(AdapterError::InvalidResponse(format!(
                                "the agent endpoint returned more than {} tool calls",
                                crate::MAX_TOOL_CALLS
                            )));
                        }
                        let call = partial_calls.entry(delta.index).or_default();
                        if let Some(id) = delta.id {
                            call.id.push_str(&id);
                        }
                        if let Some(function) = delta.function {
                            if let Some(name) = function.name {
                                call.name.push_str(&name);
                            }
                            if let Some(arguments) = function.arguments {
                                tool_argument_bytes = tool_argument_bytes
                                    .checked_add(arguments.len())
                                    .filter(|size| *size <= crate::MAX_TOOL_ARGUMENT_BYTES)
                                    .ok_or_else(|| {
                                        AdapterError::InvalidResponse(format!(
                                            "streamed tool arguments exceed {} bytes",
                                            crate::MAX_TOOL_ARGUMENT_BYTES
                                        ))
                                    })?;
                                call.arguments.push_str(&arguments);
                            }
                        }
                    }
                }
                Ok(())
            })
            .await?;

            crate::require_dispatchable(
                saw_done || finish_reason.is_some(),
                finish_reason.as_deref(),
                partial_calls.len(),
            )?;
            let tool_calls = partial_calls
                .into_iter()
                .map(|(index, call)| {
                    if call.name.is_empty() {
                        return Err(AdapterError::InvalidResponse(format!(
                            "tool call {index} has no function name"
                        )));
                    }
                    let arguments = if call.arguments.trim().is_empty() {
                        Value::Object(Default::default())
                    } else {
                        serde_json::from_str(&call.arguments).map_err(|error| {
                            AdapterError::InvalidToolArguments {
                                tool: call.name.clone(),
                                detail: error.to_string(),
                            }
                        })?
                    };
                    Ok(ToolCall {
                        id: if call.id.is_empty() {
                            format!("openai-call-{index}")
                        } else {
                            call.id
                        },
                        name: call.name,
                        arguments,
                    })
                })
                .collect::<Result<Vec<_>, AdapterError>>()?;

            Ok(AssistantResponse {
                content,
                tool_calls,
                reasoning: Some(reasoning).filter(|text| !text.is_empty()),
                finish_reason,
                provider_blocks: None,
                usage,
                compaction: None,
            })
        }
        .await;
        if result.is_err() && began {
            self.failed = Some(FailedResponse { usage });
        }
        result
    }
}

/// Token counts from a chat-completions `usage` object. Cached prompt
/// tokens, when reported, count as cache reads and not as input.
fn openai_usage(usage: &Value) -> Option<TokenUsage> {
    let (prompt, completion) = (
        usage["prompt_tokens"].as_u64(),
        usage["completion_tokens"].as_u64(),
    );
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    let prompt = prompt.unwrap_or(0);
    let cached = usage["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0)
        .min(prompt);
    Some(TokenUsage {
        input: prompt - cached,
        output: completion.unwrap_or(0),
        cache_read: cached,
        cache_write: 0,
        cache_write_1h: 0,
        compactions: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::serve_once;
    use serde_json::json;
    use xshell_core::{ChatMessage, ChatRequest, ToolCall};

    #[test]
    fn openai_base_url_accepts_optional_v1_suffix() {
        let without = OpenAiCompatibleAdapter::new("http://localhost:1234", "model", None);
        let with = OpenAiCompatibleAdapter::new("http://localhost:1234/v1", "model", None);
        assert_eq!(
            without.endpoint(),
            "http://localhost:1234/v1/chat/completions"
        );
        assert_eq!(with.endpoint(), without.endpoint());
    }

    /// One message as the adapter would send it.
    fn encoded(message: &ChatMessage, images: &xshell_core::ImageBytes, vision: bool) -> Value {
        let messages = [message.clone()];
        let laid = lay_out(&messages, images, vision, None);
        serde_json::to_value(OpenAiMessage::from(&laid[0])).unwrap()
    }

    #[test]
    fn images_are_sent_as_data_url_parts() {
        let image = xshell_core::ImageRef::new(
            "ab".repeat(32),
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
        let message = ChatMessage::user("look").with_images([image]);
        let sent = encoded(&message, &bytes, true);
        assert_eq!(
            sent["content"],
            json!([
                {"type": "text", "text": "look\n[image: plot.png, 8x8]"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,cG5n"}},
            ])
        );
        // A model without vision gets text only.
        let blind = encoded(&message, &bytes, false);
        assert!(
            blind["content"]
                .as_str()
                .unwrap()
                .contains("not configured for images")
        );
    }

    #[tokio::test]
    async fn streams_sse_and_reassembles_tool_arguments() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello \",\"tool_calls\":[]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"world\",\"tool_calls\":[",
            "{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read_\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":",
            "{\"name\":\"file\",\"arguments\":\"th\\\":\\\"README.md\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, server) = serve_once("text/event-stream", body.into());
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "test-model", None);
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
        let request = server.join().unwrap();

        assert_eq!(deltas, "hello world");
        assert_eq!(response.content, deltas);
        assert_eq!(response.tool_calls[0].id, "call_1");
        assert_eq!(response.tool_calls[0].name, "read_file");
        assert_eq!(response.tool_calls[0].arguments["path"], "README.md");
        assert!(request.contains("\"stream\":true"));
        assert!(request.contains("\"stream_options\":{\"include_usage\":true}"));
        // No limit configured: the server's default applies.
        assert!(!request.contains("max_tokens"));
        assert!(!request.contains("max_completion_tokens"));
        assert!(!request.contains("reasoning_effort"));
    }

    #[tokio::test]
    async fn sends_the_configured_output_limit() {
        let (base_url, server) = serve_once(
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                .into(),
        );
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "test-model", None)
            .with_max_output_tokens(Some(32768));
        adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert!(server.join().unwrap().contains("\"max_tokens\":32768"));
    }

    #[tokio::test]
    async fn a_reasoning_effort_is_sent_and_moves_the_limit_to_the_newer_field() {
        let (base_url, server) = serve_once(
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                .into(),
        );
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "test-model", None)
            .with_max_output_tokens(Some(32768))
            .with_reasoning_effort(Some("high".into()));
        adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await
            .unwrap();
        let request = server.join().unwrap();
        assert!(
            request.contains("\"reasoning_effort\":\"high\""),
            "{request}"
        );
        assert!(
            request.contains("\"max_completion_tokens\":32768"),
            "{request}"
        );
        assert!(!request.contains("\"max_tokens\""), "{request}");
    }

    #[test]
    fn a_think_level_is_sent_as_effort_and_as_the_template_switch() {
        let fields = |base_url: &str, effort: Option<&str>, think: Option<ThinkLevel>| {
            let adapter = OpenAiCompatibleAdapter::new(base_url, "m", None)
                .with_reasoning_effort(effort.map(str::to_owned))
                .with_think(think);
            json!({
                "reasoning_effort": adapter.effort(),
                "chat_template_kwargs": adapter.template_kwargs(),
            })
        };
        let local = "http://127.0.0.1:8000/v1";
        assert_eq!(
            fields(local, None, Some(ThinkLevel::High)),
            json!({"reasoning_effort": "high", "chat_template_kwargs": {"enable_thinking": true}})
        );
        assert_eq!(
            fields(local, None, Some(ThinkLevel::Off)),
            json!({"reasoning_effort": null, "chat_template_kwargs": {"enable_thinking": false}})
        );
        assert_eq!(
            fields(local, None, None),
            json!({"reasoning_effort": null, "chat_template_kwargs": null})
        );
        // The profile's own effort wins.
        assert_eq!(
            fields(local, Some("low"), Some(ThinkLevel::Xhigh))["reasoning_effort"],
            "low"
        );
        // OpenAI's API renders no template: the effort alone.
        let openai = "https://api.openai.com/v1";
        assert_eq!(
            fields(openai, None, Some(ThinkLevel::High)),
            json!({"reasoning_effort": "high", "chat_template_kwargs": null})
        );
        assert_eq!(
            fields(openai, None, Some(ThinkLevel::Off)),
            json!({"reasoning_effort": null, "chat_template_kwargs": null})
        );
    }

    #[tokio::test]
    async fn think_off_reaches_the_request_body() {
        let (base_url, server) = serve_once(
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                .into(),
        );
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "test-model", None)
            .with_think(Some(ThinkLevel::Off));
        adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await
            .unwrap();
        let request = server.join().unwrap();
        assert!(
            request.contains("\"chat_template_kwargs\":{\"enable_thinking\":false}"),
            "{request}"
        );
        assert!(!request.contains("reasoning_effort"), "{request}");
    }

    #[test]
    fn the_limit_field_follows_the_endpoint() {
        let fields = |base_url: &str, effort: Option<&str>| {
            let adapter = OpenAiCompatibleAdapter::new(base_url, "m", None)
                .with_max_output_tokens(Some(100))
                .with_reasoning_effort(effort.map(str::to_owned));
            serde_json::to_value(adapter.output_limit()).unwrap()
        };
        // OpenAI's own API refuses the older field for its reasoning models.
        assert_eq!(
            fields("https://api.openai.com/v1", None),
            json!({"max_completion_tokens": 100})
        );
        assert_eq!(
            fields("https://API.OpenAI.com", None),
            json!({"max_completion_tokens": 100})
        );
        // Another server may know only the older one.
        assert_eq!(
            fields("http://127.0.0.1:8000/v1", None),
            json!({"max_tokens": 100})
        );
        // A host that only resembles OpenAI's is another server.
        assert_eq!(
            fields("https://api.openai.com.example.net/v1", None),
            json!({"max_tokens": 100})
        );
        assert_eq!(
            fields("http://127.0.0.1:8000/v1", Some("low")),
            json!({"max_completion_tokens": 100})
        );
        // No limit: neither field, and no effort unless one is set.
        let unlimited = OpenAiCompatibleAdapter::new("https://api.openai.com", "m", None);
        assert_eq!(
            serde_json::to_value(unlimited.output_limit()).unwrap(),
            json!({})
        );
    }

    const READ_CALL: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",",
        "\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]}}]}\n\n"
    );

    /// Stream `body` and return the adapter's result.
    async fn stream(body: String) -> Result<AssistantResponse, AdapterError> {
        let (base_url, server) = serve_once("text/event-stream", body);
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "test-model", None);
        let result = adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await;
        server.join().unwrap();
        result
    }

    fn assert_refused(result: Result<AssistantResponse, AdapterError>, reason: &str) {
        match result {
            Err(
                error @ (AdapterError::InvalidResponse(_)
                | AdapterError::Interrupted(_)
                | AdapterError::ToolCallCutOff { .. }
                | AdapterError::StreamError(_)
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

    #[tokio::test]
    async fn f9_tool_calls_need_a_completed_stream() {
        // EOF after tool deltas, with neither `[DONE]` nor a finish reason.
        assert_refused(
            stream(READ_CALL.to_owned()).await,
            "ended before the provider finished it",
        );
        // Either completion signal alone is enough.
        let done = stream(format!("{READ_CALL}data: [DONE]\n\n"))
            .await
            .unwrap();
        assert_eq!(done.tool_calls[0].name, "read_file");
        let finished = stream(format!(
            "{READ_CALL}data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n"
        ))
        .await
        .unwrap();
        assert_eq!(finished.tool_calls.len(), 1);
    }

    #[tokio::test]
    async fn f9_truncated_and_filtered_responses_dispatch_nothing() {
        for (reason, expected) in [
            ("length", "output token limit"),
            ("content_filter", "content filter"),
            ("unexpected", "reason \"unexpected\""),
        ] {
            assert_refused(
                stream(format!(
                    "{READ_CALL}data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{reason}\"}}]}}\n\ndata: [DONE]\n\n"
                ))
                .await,
                expected,
            );
        }
    }

    #[tokio::test]
    async fn a_cut_off_tool_call_keeps_the_tokens_reported() {
        let body = format!(
            "{READ_CALL}data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"length\"}}]}}\n\n\
data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":40,\"completion_tokens\":4096}}}}\n\n\
data: [DONE]\n\n"
        );
        let (base_url, server) = serve_once("text/event-stream", body);
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "test-model", None);
        let result = adapter
            .chat_stream(
                ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new()),
                &mut |_| {},
            )
            .await;
        server.join().unwrap();
        assert!(
            matches!(
                result,
                Err(AdapterError::ToolCallCutOff {
                    calls: 1,
                    tool: None
                })
            ),
            "{result:?}"
        );
        let usage = adapter.take_failed_response().unwrap().usage.unwrap();
        assert_eq!((usage.input, usage.output), (40, 4096));
        assert_eq!(adapter.take_failed_response(), None);
    }

    #[tokio::test]
    async fn f26_nothing_is_accepted_after_the_response_ends() {
        const FINISHED: &str =
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        // A call after the end marker.
        assert_refused(
            stream(format!("{FINISHED}data: [DONE]\n\n{READ_CALL}")).await,
            "after the end of its response",
        );
        // A call after the finish reason, with and without an end marker.
        for tail in ["", "data: [DONE]\n\n"] {
            assert_refused(
                stream(format!("{FINISHED}{READ_CALL}{tail}")).await,
                "after it finished the response",
            );
        }
        // A finish reason given early does not vouch for a call that follows
        // a first one.
        assert_refused(
            stream(format!("{READ_CALL}{FINISHED}{READ_CALL}data: [DONE]\n\n")).await,
            "after it finished the response",
        );
        // What real servers send after the finish reason is still accepted:
        // a chunk carrying only token counts, blank lines and a second marker.
        let response = stream(format!(
            "{READ_CALL}{FINISHED}data: {{\"choices\":[],\"usage\":{{}}}}\n\n\
data: [DONE]\n\n\ndata: [DONE]\n\n"
        ))
        .await
        .unwrap();
        assert_eq!(response.tool_calls.len(), 1);
    }

    #[tokio::test]
    async fn f9_text_only_responses_are_not_held_to_the_tool_rule() {
        // No tool call, no effect: a stream without a completion marker still
        // yields its text.
        let response =
            stream("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n".to_owned())
                .await
                .unwrap();
        assert_eq!(response.content, "partial");
        assert!(response.tool_calls.is_empty());
    }

    #[tokio::test]
    async fn f9_mid_stream_errors_fail_the_response() {
        assert_refused(
            stream(format!(
                "{READ_CALL}data: {{\"error\":{{\"message\":\"upstream exploded\",\"code\":502}}}}\n\ndata: [DONE]\n\n"
            ))
            .await,
            "upstream exploded",
        );
        // A context overflow reported mid-stream keeps its own variant, so the
        // engine can still compact and retry.
        let overflow = stream(
            "data: {\"error\":{\"message\":\"This model's maximum context length is 32768 tokens. However, you requested 40000 tokens\",\"code\":\"context_length_exceeded\"}}\n\n".to_owned(),
        )
        .await;
        assert!(
            matches!(overflow, Err(AdapterError::ContextOverflow { .. })),
            "got {overflow:?}"
        );
    }

    #[tokio::test]
    async fn f9_extra_choices_and_unnamed_calls_are_rejected() {
        assert_refused(
            stream(
                "data: {\"choices\":[{\"index\":1,\"delta\":{\"content\":\"other\"}}]}\n\ndata: [DONE]\n\n"
                    .to_owned(),
            )
            .await,
            "streamed choice 1",
        );
        assert_refused(
            stream(
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",",
                    "\"function\":{\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n"
                )
                .to_owned(),
            )
            .await,
            "has no function name",
        );
        // Partial arguments that do not parse were already refused.
        assert_refused(
            stream(concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",",
                "\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\ndata: [DONE]\n\n"
            ).to_owned())
            .await,
            "invalid arguments",
        );
    }

    #[tokio::test]
    async fn collects_reasoning_and_finish_reason_apart_from_content() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"more\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{}}\n\n",
            "data: {\"choices\":[],\"usage\":{\"completion_tokens\":3}}\n\n",
            "data: [DONE]\n\n"
        );
        let (base_url, server) = serve_once("text/event-stream", body.into());
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "test-model", None);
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

        assert_eq!(deltas, "answer");
        assert_eq!(response.content, "answer");
        assert_eq!(response.reasoning.as_deref(), Some("think more"));
        assert_eq!(response.finish_reason.as_deref(), Some("stop"));
        // The empty `usage` object is not a report; the later one is.
        let usage = response.usage.unwrap();
        assert_eq!((usage.input, usage.output), (0, 3));
    }

    #[test]
    fn replays_assistant_reasoning_as_reasoning_content() {
        let message =
            ChatMessage::assistant("done").with_reasoning(Some("checked the file".into()));
        let encoded = encoded(&message, &Default::default(), false);
        assert_eq!(encoded["reasoning_content"], "checked the file");

        let plain = super::tests::encoded(&ChatMessage::assistant("x"), &Default::default(), false);
        assert!(plain.get("reasoning_content").is_none());
    }

    #[test]
    fn serializes_openai_tool_results_by_call_id() {
        let call = ToolCall {
            id: "call_123".into(),
            name: "read_file".into(),
            arguments: json!({"path": "README.md"}),
        };
        let message = ChatMessage::tool_result(&call, "contents");
        let encoded = encoded(&message, &Default::default(), false);
        assert_eq!(encoded["role"], "tool");
        assert_eq!(encoded["tool_call_id"], "call_123");
        assert!(encoded.get("tool_name").is_none());
    }
}
