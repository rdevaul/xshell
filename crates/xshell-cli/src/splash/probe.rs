//! Finding out what a model server is and what a model on it can do, from
//! what the server itself reports. See docs/model-discovery.md.

use super::endpoint::{self, strip_v1, with_v1};
use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerKind {
    Ollama,
    LmStudio,
    LlamaCpp,
    Vllm,
    OpenRouter,
    OpenAi,
    Anthropic,
    /// Some other OpenAI-compatible server (oMLX, SGLang, a gateway).
    OpenAiCompatible,
}

impl ServerKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::LlamaCpp => "llama.cpp",
            Self::Vllm => "vLLM",
            Self::OpenRouter => "OpenRouter",
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::OpenAiCompatible => "OpenAI-compatible",
        }
    }

    /// The provider name xshell's configuration uses for it.
    pub fn provider(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::Anthropic => "anthropic",
            _ => "openai",
        }
    }

    pub fn takes_key(self) -> bool {
        !matches!(self, Self::Ollama)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    pub kind: ServerKind,
    /// The API root that answered, without an operation path.
    pub root: String,
    pub models: Vec<String>,
    pub latency: Duration,
}

impl Discovery {
    /// The `base_url` to save for this server.
    pub fn base_url(&self) -> String {
        match self.kind {
            ServerKind::Ollama | ServerKind::Anthropic => strip_v1(&self.root).to_owned(),
            _ => with_v1(&self.root),
        }
    }
}

/// What the server says about one model. Every field is what was reported,
/// with where it came from; nothing is guessed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelInfo {
    /// The longest context the model takes.
    pub max_context: Option<Reported<usize>>,
    /// The window it is loaded or served with now.
    pub running_context: Option<Reported<usize>>,
    /// The most tokens one reply may have.
    pub max_output: Option<Reported<usize>>,
    pub thinking: Option<Reported<bool>>,
    pub tools: Option<Reported<bool>>,
    pub vision: Option<Reported<bool>>,
    /// The endpoint takes a reasoning effort.
    pub effort: Option<Reported<bool>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reported<T> {
    pub value: T,
    pub source: &'static str,
}

fn reported<T>(value: T, source: &'static str) -> Option<Reported<T>> {
    Some(Reported { value, source })
}

pub fn client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .build()
        .unwrap_or_default()
}

fn authorize(request: RequestBuilder, kind: ServerKind, key: Option<&str>) -> RequestBuilder {
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return match kind {
            ServerKind::Anthropic => request.header("anthropic-version", "2023-06-01"),
            _ => request,
        };
    };
    match kind {
        ServerKind::Anthropic => request
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        _ => request.bearer_auth(key),
    }
}

async fn get_json(
    client: &Client,
    url: &str,
    kind: ServerKind,
    key: Option<&str>,
    timeout: Duration,
) -> Result<(Value, Duration)> {
    let start = Instant::now();
    let response = authorize(client.get(url), kind, key)
        .timeout(timeout)
        .send()
        .await?;
    let elapsed = start.elapsed();
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!(KeyNeeded);
    }
    if !status.is_success() {
        bail!("{url} answered {status}");
    }
    Ok((response.json().await?, elapsed))
}

/// The server answered but wants a (different) API key.
#[derive(Debug)]
pub struct KeyNeeded;

impl std::fmt::Display for KeyNeeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the server wants an API key")
    }
}

impl std::error::Error for KeyNeeded {}

pub fn key_needed(error: &anyhow::Error) -> bool {
    error.downcast_ref::<KeyNeeded>().is_some()
}

fn strings(value: &Value, list: &str, field: &str) -> Vec<String> {
    value[list]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item[field].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Find the server at the first of `roots` that answers.
pub async fn discover(client: &Client, roots: &[String], key: Option<&str>) -> Result<Discovery> {
    if roots.is_empty() {
        bail!("type the server's address");
    }
    let mut last_error = None;
    for root in roots {
        match discover_at(client, root, key).await {
            Ok(found) => return Ok(found),
            Err(error) if key_needed(&error) => return Err(error),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("nothing answered")))
}

async fn discover_at(client: &Client, root: &str, key: Option<&str>) -> Result<Discovery> {
    let quick = Duration::from_secs(4);
    let host = endpoint::host(root).to_ascii_lowercase();
    let bare = strip_v1(root);
    if host == "api.anthropic.com" {
        let (list, latency) = get_json(
            client,
            &format!("{bare}/v1/models"),
            ServerKind::Anthropic,
            key,
            quick,
        )
        .await?;
        return Ok(Discovery {
            kind: ServerKind::Anthropic,
            root: bare.to_owned(),
            models: strings(&list, "data", "id"),
            latency,
        });
    }
    if !host.ends_with("openai.com") && !host.ends_with("openrouter.ai") {
        if let Ok((tags, latency)) = get_json(
            client,
            &format!("{bare}/api/tags"),
            ServerKind::Ollama,
            None,
            quick,
        )
        .await
            && tags.get("models").is_some()
        {
            return Ok(Discovery {
                kind: ServerKind::Ollama,
                root: bare.to_owned(),
                models: strings(&tags, "models", "name"),
                latency,
            });
        }
        if let Ok((list, latency)) = get_json(
            client,
            &format!("{bare}/api/v0/models"),
            ServerKind::LmStudio,
            key,
            quick,
        )
        .await
            && list.get("data").is_some()
        {
            let models = list["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|model| model["type"].as_str() != Some("embeddings"))
                .filter_map(|model| model["id"].as_str().map(str::to_owned))
                .collect();
            return Ok(Discovery {
                kind: ServerKind::LmStudio,
                root: bare.to_owned(),
                models,
                latency,
            });
        }
    }
    let v1 = with_v1(root);
    let (list, latency) = get_json(
        client,
        &format!("{v1}/models"),
        ServerKind::OpenAiCompatible,
        key,
        quick,
    )
    .await?;
    let models = strings(&list, "data", "id");
    if list.get("data").is_none() {
        bail!("{v1}/models is not a model list");
    }
    let kind = if host.ends_with("openrouter.ai") {
        ServerKind::OpenRouter
    } else if host == "api.openai.com" {
        ServerKind::OpenAi
    } else if list["data"][0].get("max_model_len").is_some() {
        ServerKind::Vllm
    } else if list["data"][0]["owned_by"].as_str() == Some("llamacpp")
        || get_json(
            client,
            &format!("{bare}/props"),
            ServerKind::LlamaCpp,
            key,
            quick,
        )
        .await
        .is_ok_and(|(props, _)| {
            props.get("default_generation_settings").is_some() || props.get("n_ctx").is_some()
        })
    {
        ServerKind::LlamaCpp
    } else {
        ServerKind::OpenAiCompatible
    };
    Ok(Discovery {
        kind,
        root: v1,
        models,
        latency,
    })
}

fn as_usize(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
}

/// What `server` reports about `model`.
pub async fn inspect(
    client: &Client,
    server: &Discovery,
    model: &str,
    key: Option<&str>,
) -> Result<ModelInfo> {
    let timeout = Duration::from_secs(10);
    let bare = strip_v1(&server.root);
    let mut info = ModelInfo::default();
    match server.kind {
        ServerKind::Ollama => {
            let response = client
                .post(format!("{bare}/api/show"))
                .json(&json!({ "model": model }))
                .timeout(timeout)
                .send()
                .await?;
            if !response.status().is_success() {
                bail!("Ollama has no model {model:?}");
            }
            let show: Value = response.json().await?;
            info = parse_ollama_show(&show);
            if let Ok((ps, _)) = get_json(
                client,
                &format!("{bare}/api/ps"),
                server.kind,
                None,
                timeout,
            )
            .await
                && let Some(running) = parse_ollama_ps(&ps, model)
            {
                info.running_context = reported(running, "Ollama /api/ps");
            }
        }
        ServerKind::LmStudio => {
            let (entry, _) = get_json(
                client,
                &format!("{bare}/api/v0/models/{model}"),
                server.kind,
                key,
                timeout,
            )
            .await?;
            info = parse_lmstudio(&entry);
        }
        ServerKind::LlamaCpp => {
            let (props, _) =
                get_json(client, &format!("{bare}/props"), server.kind, key, timeout).await?;
            info = parse_llamacpp_props(&props);
        }
        ServerKind::Vllm | ServerKind::OpenAiCompatible | ServerKind::OpenAi => {
            let (list, _) = get_json(
                client,
                &format!("{}/models", with_v1(&server.root)),
                server.kind,
                key,
                timeout,
            )
            .await?;
            if let Some(entry) = find(&list, model) {
                info = parse_openai_entry(entry);
            }
        }
        ServerKind::OpenRouter => {
            let (list, _) = get_json(
                client,
                &format!("{}/models", with_v1(&server.root)),
                server.kind,
                key,
                timeout,
            )
            .await?;
            if let Some(entry) = find(&list, model) {
                info = parse_openrouter(entry);
            }
        }
        ServerKind::Anthropic => {
            let (entry, _) = get_json(
                client,
                &format!("{bare}/v1/models/{model}"),
                server.kind,
                key,
                timeout,
            )
            .await?;
            info = parse_anthropic(&entry);
        }
    }
    Ok(info)
}

fn find<'a>(list: &'a Value, model: &str) -> Option<&'a Value> {
    list["data"]
        .as_array()?
        .iter()
        .find(|entry| entry["id"].as_str() == Some(model))
}

pub fn parse_ollama_show(show: &Value) -> ModelInfo {
    let mut info = ModelInfo::default();
    if let Some(details) = show["model_info"].as_object() {
        info.max_context = details
            .iter()
            .find(|(key, _)| key.ends_with(".context_length"))
            .and_then(|(_, value)| as_usize(value))
            .and_then(|value| reported(value, "Ollama /api/show model_info"));
    }
    if let Some(parameters) = show["parameters"].as_str() {
        let num_ctx = parameters.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("num_ctx"))
                .then(|| words.next().and_then(|value| value.parse().ok()))
                .flatten()
        });
        if let Some(num_ctx) = num_ctx {
            info.running_context = reported(num_ctx, "Ollama /api/show parameters num_ctx");
        }
    }
    if let Some(capabilities) = show["capabilities"].as_array() {
        let has = |name: &str| {
            capabilities
                .iter()
                .any(|value| value.as_str() == Some(name))
        };
        let source = "Ollama /api/show capabilities";
        info.thinking = reported(has("thinking"), source);
        info.tools = reported(has("tools"), source);
        info.vision = reported(has("vision"), source);
    }
    info
}

pub fn parse_ollama_ps(ps: &Value, model: &str) -> Option<usize> {
    ps["models"]
        .as_array()?
        .iter()
        .find(|entry| {
            entry["name"].as_str() == Some(model) || entry["model"].as_str() == Some(model)
        })
        .and_then(|entry| as_usize(&entry["context_length"]))
}

pub fn parse_lmstudio(entry: &Value) -> ModelInfo {
    let source = "LM Studio /api/v0/models";
    let capabilities: Vec<&str> = entry["capabilities"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    ModelInfo {
        max_context: as_usize(&entry["max_context_length"]).and_then(|v| reported(v, source)),
        running_context: as_usize(&entry["loaded_context_length"])
            .and_then(|v| reported(v, source)),
        vision: entry["type"]
            .as_str()
            .and_then(|kind| reported(kind == "vlm", source)),
        tools: entry
            .get("capabilities")
            .and_then(|_| reported(capabilities.contains(&"tool_use"), source)),
        ..ModelInfo::default()
    }
}

pub fn parse_llamacpp_props(props: &Value) -> ModelInfo {
    let source = "llama.cpp /props";
    let n_ctx = as_usize(&props["default_generation_settings"]["n_ctx"])
        .or_else(|| as_usize(&props["n_ctx"]));
    ModelInfo {
        running_context: n_ctx.and_then(|v| reported(v, source)),
        vision: props["modalities"]["vision"]
            .as_bool()
            .and_then(|v| reported(v, source)),
        ..ModelInfo::default()
    }
}

/// How hard `model` thinks when a request does not say, where the server at
/// `base_url` reports it. A redirect is not followed: it could take the key
/// elsewhere.
pub async fn default_think(
    base_url: &str,
    model: &str,
    key: Option<&str>,
) -> Result<Option<String>> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let (list, _) = get_json(
        &client,
        &format!("{}/models", with_v1(strip_v1(base_url))),
        ServerKind::OpenAiCompatible,
        key,
        Duration::from_secs(4),
    )
    .await?;
    Ok(find(&list, model).and_then(parse_default_think))
}

/// REXL3's `reasoning.default`: the level a request that names none gets,
/// and whether it thinks at all.
fn parse_default_think(entry: &Value) -> Option<String> {
    let default = &entry["reasoning"]["default"];
    if default["thinks"].as_bool() == Some(false) {
        return Some("off".into());
    }
    // It is shown in a list, so it has to be a word.
    default["level"]
        .as_str()
        .filter(|level| (1..=16).contains(&level.len()))
        .filter(|level| {
            level
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .map(|level| if level == "none" { "off" } else { level }.to_owned())
}

pub fn parse_openai_entry(entry: &Value) -> ModelInfo {
    let source = "/v1/models max_model_len";
    let length = as_usize(&entry["max_model_len"]);
    ModelInfo {
        max_context: length.and_then(|v| reported(v, source)),
        running_context: length.and_then(|v| reported(v, source)),
        ..ModelInfo::default()
    }
}

pub fn parse_openrouter(entry: &Value) -> ModelInfo {
    let source = "OpenRouter /models";
    let parameters: Vec<&str> = entry["supported_parameters"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let modalities: Vec<&str> = entry["architecture"]["input_modalities"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let reasoning = parameters.contains(&"reasoning") || parameters.contains(&"reasoning_effort");
    ModelInfo {
        max_context: as_usize(&entry["context_length"]).and_then(|v| reported(v, source)),
        running_context: as_usize(&entry["top_provider"]["context_length"])
            .or_else(|| as_usize(&entry["context_length"]))
            .and_then(|v| reported(v, source)),
        max_output: as_usize(&entry["top_provider"]["max_completion_tokens"])
            .and_then(|v| reported(v, source)),
        thinking: entry
            .get("supported_parameters")
            .and_then(|_| reported(reasoning, source)),
        tools: entry
            .get("supported_parameters")
            .and_then(|_| reported(parameters.contains(&"tools"), source)),
        vision: entry
            .get("architecture")
            .and_then(|_| reported(modalities.contains(&"image"), source)),
        effort: parameters
            .contains(&"reasoning_effort")
            .then_some(Reported {
                value: true,
                source,
            }),
    }
}

pub fn parse_anthropic(entry: &Value) -> ModelInfo {
    let source = "Anthropic /v1/models";
    ModelInfo {
        max_context: as_usize(&entry["max_input_tokens"])
            .or_else(|| as_usize(&entry["context_window"]))
            .and_then(|v| reported(v, source)),
        max_output: as_usize(&entry["max_tokens"])
            .or_else(|| as_usize(&entry["max_output_tokens"]))
            .and_then(|v| reported(v, source)),
        ..ModelInfo::default()
    }
}

/// Send the model the smallest request it answers, to show it works.
pub async fn test(
    client: &Client,
    server: &Discovery,
    model: &str,
    key: Option<&str>,
    context_tokens: Option<usize>,
) -> Result<Duration> {
    let timeout = Duration::from_secs(180);
    let start = Instant::now();
    let bare = strip_v1(&server.root);
    let messages = json!([{ "role": "user", "content": "Reply with OK." }]);
    let request = match server.kind {
        ServerKind::Ollama => {
            let mut options = json!({ "num_predict": 1 });
            if let Some(num_ctx) = context_tokens {
                options["num_ctx"] = json!(num_ctx);
            }
            client.post(format!("{bare}/api/chat")).json(&json!({
                "model": model,
                "messages": messages,
                "stream": false,
                "options": options,
            }))
        }
        ServerKind::Anthropic => client
            .post(format!("{bare}/v1/messages"))
            .json(&json!({ "model": model, "messages": messages, "max_tokens": 1 })),
        ServerKind::OpenAi => client
            .post(format!("{}/chat/completions", with_v1(&server.root)))
            .json(&json!({ "model": model, "messages": messages, "max_completion_tokens": 16 })),
        _ => client
            .post(format!("{}/chat/completions", with_v1(&server.root)))
            .json(&json!({ "model": model, "messages": messages, "max_tokens": 1 })),
    };
    let response = authorize(request, server.kind, key)
        .timeout(timeout)
        .send()
        .await
        .context("the model did not answer")?;
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        bail!(KeyNeeded);
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let detail = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value["error"]["message"]
                    .as_str()
                    .or_else(|| value["error"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| status.to_string());
        bail!("the model refused the test: {}", one_line(&detail, 80));
    }
    Ok(start.elapsed())
}

pub fn one_line(text: &str, limit: usize) -> String {
    let flat: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > limit {
        let cut: String = flat.chars().take(limit.saturating_sub(1)).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

/// A short reason for an error, for one line of the welcome screen.
pub fn reason(error: &anyhow::Error) -> String {
    if key_needed(error) {
        return "the server wants an API key".into();
    }
    if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        if error.is_timeout() {
            return "no answer (timed out)".into();
        }
        if error.is_connect() {
            return "cannot connect".into();
        }
        if error.is_decode() {
            return "the answer was not JSON".into();
        }
    }
    one_line(&format!("{error:#}"), 70)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_reports_its_window_and_capabilities() {
        let show = json!({
            "parameters": "stop \"<|im_end|>\"\nnum_ctx                        40960",
            "model_info": { "qwen3.context_length": 131072, "general.architecture": "qwen3" },
            "capabilities": ["completion", "tools", "thinking"]
        });
        let info = parse_ollama_show(&show);
        assert_eq!(info.max_context.unwrap().value, 131072);
        assert_eq!(info.running_context.unwrap().value, 40960);
        assert!(info.thinking.unwrap().value && info.tools.unwrap().value);
        assert!(!info.vision.unwrap().value);
        let ps = json!({ "models": [{ "name": "qwen3:8b", "model": "qwen3:8b", "context_length": 32768 }] });
        assert_eq!(parse_ollama_ps(&ps, "qwen3:8b"), Some(32768));
        assert_eq!(parse_ollama_ps(&ps, "other"), None);
    }

    #[test]
    fn other_servers_report_what_they_can() {
        let lm = parse_lmstudio(&json!({
            "id": "qwen2.5-vl", "type": "vlm", "max_context_length": 32768,
            "loaded_context_length": 8192, "capabilities": ["tool_use"]
        }));
        assert_eq!(lm.running_context.unwrap().value, 8192);
        assert!(lm.vision.unwrap().value && lm.tools.unwrap().value);
        let llama =
            parse_llamacpp_props(&json!({ "default_generation_settings": { "n_ctx": 16384 } }));
        assert_eq!(llama.running_context.unwrap().value, 16384);
        let vllm = parse_openai_entry(&json!({ "id": "m", "max_model_len": 65536 }));
        assert_eq!(vllm.max_context.unwrap().value, 65536);
        let router = parse_openrouter(&json!({
            "id": "x/y", "context_length": 200000,
            "top_provider": { "max_completion_tokens": 64000 },
            "supported_parameters": ["tools", "reasoning", "reasoning_effort"],
            "architecture": { "input_modalities": ["text", "image"] }
        }));
        assert_eq!(router.max_output.unwrap().value, 64000);
        assert!(router.effort.unwrap().value && router.vision.unwrap().value);
        let claude =
            parse_anthropic(&json!({ "id": "c", "max_input_tokens": 200000, "max_tokens": 64000 }));
        assert_eq!(claude.max_context.unwrap().value, 200000);
        assert!(parse_anthropic(&json!({ "id": "c" })).max_context.is_none());
    }

    #[test]
    fn a_server_may_say_how_hard_it_thinks_by_default() {
        let says = |default: Value| {
            parse_default_think(&json!({ "id": "m", "reasoning": { "default": default } }))
        };
        assert_eq!(
            says(json!({ "thinks": true, "level": "high" })).as_deref(),
            Some("high")
        );
        // Not one of xshell's levels, and still what the server uses.
        assert_eq!(says(json!({ "level": "max" })).as_deref(), Some("max"));
        for off in [
            json!({ "thinks": false, "level": null }),
            json!({ "level": "none" }),
        ] {
            assert_eq!(says(off).as_deref(), Some("off"));
        }
        for nothing in [
            json!(null),
            json!({ "thinks": true, "level": null }),
            json!({ "level": "" }),
            json!({ "level": "hi\u{1b}[2J" }),
            json!({ "level": "a level that is far too long" }),
        ] {
            assert_eq!(says(nothing.clone()), None, "{nothing}");
        }
        assert_eq!(parse_default_think(&json!({ "id": "m" })), None);
    }

    #[test]
    fn saved_base_urls_follow_the_provider() {
        let found = |kind, root: &str| Discovery {
            kind,
            root: root.into(),
            models: Vec::new(),
            latency: Duration::ZERO,
        };
        assert_eq!(
            found(ServerKind::Ollama, "http://h:11434").base_url(),
            "http://h:11434"
        );
        assert_eq!(
            found(ServerKind::LmStudio, "http://h:1234").base_url(),
            "http://h:1234/v1"
        );
        assert_eq!(
            found(ServerKind::OpenRouter, "https://openrouter.ai/api/v1").base_url(),
            "https://openrouter.ai/api/v1"
        );
    }

    #[test]
    fn reasons_fit_on_one_line() {
        assert_eq!(one_line("a\nb\tc", 10), "a b c");
        assert_eq!(one_line("abcdefghijkl", 5), "abcd…");
    }

    /// Discovery and inspection against a fake Ollama.
    #[tokio::test]
    async fn an_ollama_server_is_found_and_inspected() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let body = if request.starts_with("GET /api/tags") {
                    json!({ "models": [{ "name": "qwen3:8b" }, { "name": "llama3.2" }] })
                } else if request.starts_with("POST /api/show") {
                    json!({ "model_info": { "qwen3.context_length": 131072 },
                            "capabilities": ["completion", "tools"] })
                } else {
                    json!({ "models": [] })
                };
                let body = body.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let client = client();
        let found = discover(&client, &[root], None).await.unwrap();
        assert_eq!(found.kind, ServerKind::Ollama);
        assert_eq!(found.models, ["qwen3:8b", "llama3.2"]);
        let info = inspect(&client, &found, "qwen3:8b", None).await.unwrap();
        assert_eq!(info.max_context.unwrap().value, 131072);
        assert!(info.tools.unwrap().value);
        assert!(info.running_context.is_none());
        server.join().unwrap();
    }
}
