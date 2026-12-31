mod anthropic;
mod credential;
mod images;
mod ollama;
mod openai;
mod openai_responses;

use async_trait::async_trait;
use futures_util::StreamExt;
use std::time::Duration;
use xshell_core::{
    AdapterError, AgentDescriptor, AgentEvent, AssistantResponse, ChatRequest, TokenUsage,
};

pub use anthropic::{AnthropicAdapter, AnthropicAuth, AnthropicOptions, CacheTtl};
pub use credential::{CredentialRefreshed, CredentialSource, IssuedCredential, RefreshReason};
pub use ollama::OllamaAdapter;
pub use openai::OpenAiCompatibleAdapter;
pub use openai_responses::OpenAiResponsesAdapter;

/// Time allowed to establish a TCP/TLS connection to the provider.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Time allowed between consecutive bytes of a streamed response. Applies to
/// waiting for response headers as well. Generous enough for slow local models
/// to produce the first token after prompt processing, but bounded so that a
/// stalled provider cannot wedge a detached daemon turn forever.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Absolute ceiling for one streamed model response, even if the endpoint
/// keeps sending bytes often enough to avoid the idle timeout.
const MAX_STREAM_DURATION: Duration = Duration::from_secs(60 * 60);
/// Maximum bytes buffered while waiting for a line terminator from the
/// provider. Streamed JSON chunks and SSE events are far smaller than this.
const MAX_PENDING_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum wire bytes accepted for one successful streamed response. This
/// bounds accumulated model text and tool-call data even when every event is
/// individually well formed and newline terminated.
const MAX_STREAM_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Pause before the single retry of a request whose send failed, long enough
/// for a transient route change or reset to settle.
const SEND_RETRY_DELAY: Duration = Duration::from_millis(250);
/// Error pages are diagnostic only and should never consume arbitrary memory.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TOOL_CALLS: usize = 256;
pub(crate) const MAX_TOOL_ARGUMENT_BYTES: usize = 1024 * 1024;

/// Build the HTTP client shared by all adapters. Every provider request goes
/// through this so the timeout and redirect policy is defined in exactly one
/// place.
///
/// Redirects are never followed. A followed redirect would replay the
/// request, credential and conversation included, to wherever the endpoint
/// pointed, including a plain-http URL; a provider API has no reason to
/// redirect, so the redirect is reported as the endpoint's error instead.
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(STREAM_IDLE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("static reqwest client configuration is valid")
}

/// Refuse to send a credential to `base_url` unless the connection protects
/// it: `https`, or plain `http` only to a loopback host (`localhost`,
/// `127.0.0.0/8`, `::1`), where the key never crosses a network.
///
/// The error names the scheme and host but never the credential.
pub fn check_credential_endpoint(base_url: &str) -> Result<(), AdapterError> {
    let url = reqwest::Url::parse(base_url).map_err(|error| {
        AdapterError::Unsupported(format!("the endpoint URL is not valid: {error}"))
    })?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(&url) => Ok(()),
        "http" => Err(AdapterError::Unsupported(format!(
            "refusing to send an API key over plain http to {}; use https, or http only to a \
loopback address",
            url.host_str().unwrap_or("(no host)")
        ))),
        scheme => Err(AdapterError::Unsupported(format!(
            "refusing to send an API key over the {scheme:?} scheme; use https"
        ))),
    }
}

/// Whether `base_url` is OpenAI's own API, as opposed to another server
/// that speaks the same protocol.
pub(crate) fn is_openai_host(base_url: &str) -> bool {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|host| host.eq_ignore_ascii_case("api.openai.com"))
        })
        .unwrap_or(false)
}

fn is_loopback_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    // An IPv6 host keeps its brackets in `host_str`.
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Send a provider request, retrying once if it failed before any response
/// arrived.
///
/// A pooled connection can die while it sits idle between requests, for
/// example when a network route changes or a middlebox drops its state. The
/// next request on it then fails at once, although a fresh connection would
/// succeed. Such a request never produced a response, and a chat completion
/// has no side effects beyond its cost, so one retry is safe. Timeouts are
/// not retried: a second wait of the same length rarely helps and doubles the
/// delay before the user sees the error.
pub(crate) async fn send_with_retry(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, AdapterError> {
    let retry = request.try_clone();
    let first = match request.send().await {
        Ok(response) => return Ok(response),
        Err(error) => error,
    };
    let Some(retry) = retry.filter(|_| is_retryable_send_error(&first)) else {
        return Err(transport_error(&first));
    };
    tokio::time::sleep(SEND_RETRY_DELAY).await;
    retry.send().await.map_err(|second| {
        let (first, second) = (
            describe_transport_error(&first),
            describe_transport_error(&second),
        );
        AdapterError::Transport(if first == second {
            format!("{second} (retried once with the same result)")
        } else {
            format!("{second} (retried once; the first attempt: {first})")
        })
    })
}

fn is_retryable_send_error(error: &reqwest::Error) -> bool {
    (error.is_connect() || error.is_request()) && !error.is_timeout()
}

pub(crate) fn transport_error(error: &reqwest::Error) -> AdapterError {
    AdapterError::Transport(describe_transport_error(error))
}

/// Describe a transport failure: the phase it happened in, the URL, and the
/// underlying cause.
///
/// `reqwest::Error`'s own `Display` stops at "error sending request for url
/// (...)" and leaves the cause, such as "Connection reset by peer" or "No
/// route to host", in its `source()` chain, which is the part that says what
/// actually went wrong.
fn describe_transport_error(error: &reqwest::Error) -> String {
    let url = error
        .url()
        .map_or_else(|| "the agent endpoint".to_owned(), ToString::to_string);
    let mut description = if error.is_timeout() {
        format!("timed out waiting for {url}")
    } else if error.is_connect() {
        format!("could not connect to {url}")
    } else if error.is_request() {
        format!("the request to {url} could not be sent")
    } else if error.is_body() || error.is_decode() {
        format!("the response from {url} was cut off")
    } else {
        url
    };
    // The intermediate layers ("client error (Connect)", "tcp connect error")
    // only restate the phase; the innermost cause is the one that explains it.
    let mut root = std::error::Error::source(error);
    while let Some(cause) = root.and_then(std::error::Error::source) {
        root = Some(cause);
    }
    if let Some(cause) = root {
        description.push_str(&format!(": {cause}"));
    }
    description
}

#[async_trait]
pub trait AgentAdapter: Send {
    fn descriptor(&self) -> AgentDescriptor;

    /// Whether this adapter sends images to its model. When it does not, the
    /// engine need not read image bytes: images become text placeholders.
    fn accepts_images(&self) -> bool {
        false
    }

    /// Whether the history sent to this model may only be appended to.
    ///
    /// Some models bind their signed reasoning to everything sent before it,
    /// so a message changed or removed after it was sent invalidates the
    /// reasoning that followed. For such an adapter the engine does not
    /// compact the history, does not move execution records into the system
    /// prompt, and fails a turn that overflows the context window instead of
    /// shrinking the history and retrying.
    fn append_only_history(&self) -> bool {
        false
    }

    /// Whether a user message may be added in the middle of a turn: after a
    /// response's tool results, or after an answer, before the next request
    /// (docs/steering.md). xshell then hands a message the person sends
    /// while the turn runs to the model at its next step; without it, the
    /// message waits for the next turn.
    ///
    /// True for every built-in provider. Each request carries the whole
    /// history (none keeps state on the server), a user message after tool
    /// results is a valid request for each of them (Anthropic's adapter
    /// merges it into the message holding the results, after them, as its
    /// API requires), and the message is only appended, so an append-only
    /// history with signed reasoning stays valid. An adapter whose provider
    /// requires the next message after a tool result to be the assistant's
    /// returns false.
    fn supports_steering(&self) -> bool {
        true
    }

    /// The credential refreshes since the last call: each time this
    /// adapter's credential source obtained a new credential for it.
    fn take_credential_refreshes(&mut self) -> Vec<CredentialRefreshed> {
        Vec::new()
    }

    /// What the provider sent of the response that the last
    /// [`Self::chat_stream`] call returned an error for, when a response had
    /// begun. `None` when the last call succeeded, or failed before the
    /// provider answered (a refused connection, an HTTP error status).
    ///
    /// A response that fails part-way was still generated, and is billed, so
    /// the engine counts its tokens like any other response's.
    fn take_failed_response(&mut self) -> Option<FailedResponse> {
        None
    }

    async fn chat_stream(
        &mut self,
        request: ChatRequest,
        events: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<AssistantResponse, AdapterError>;
}

/// A response that began and then failed: the stream broke, or it ended in
/// a state that cannot be acted on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FailedResponse {
    /// The tokens the provider had reported when the response failed, if it
    /// had reported any. Output is the count at the last report, which can
    /// be lower than what was generated.
    pub usage: Option<TokenUsage>,
}

async fn stream_lines(
    response: reqwest::Response,
    mut consume: impl FnMut(&str) -> Result<(), AdapterError>,
) -> Result<(), AdapterError> {
    let status = response.status();
    if !status.is_success() {
        let body = read_bounded_error(response).await?;
        if let Some((prompt_tokens, available_tokens)) = context_overflow(&body) {
            return Err(AdapterError::ContextOverflow {
                prompt_tokens,
                available_tokens,
            });
        }
        return Err(AdapterError::Http {
            status: status.as_u16(),
            // The body is whatever the endpoint sent. It is shown and logged
            // as part of the error, so nothing in it may change a terminal.
            body: xshell_core::text::strip_terminal_controls(&body),
        });
    }

    let mut stream = response.bytes_stream();
    let mut pending = Vec::<u8>::new();
    let mut total_bytes = 0_usize;
    let deadline = tokio::time::Instant::now() + MAX_STREAM_DURATION;
    loop {
        // `read_timeout` on the client covers socket-level stalls; this guard
        // additionally bounds the wait for the next frame at the stream layer
        // so HTTP/2 or proxy keepalives cannot hold the turn open indefinitely.
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(stream_duration_error());
        }
        let chunk =
            match tokio::time::timeout(remaining.min(STREAM_IDLE_TIMEOUT), stream.next()).await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(_) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(stream_duration_error());
                    }
                    return Err(AdapterError::Transport(format!(
                        "no data received from the agent endpoint for {} seconds",
                        STREAM_IDLE_TIMEOUT.as_secs()
                    )));
                }
            };
        let chunk = chunk.map_err(|error| transport_error(&error))?;
        account_response_bytes(&mut total_bytes, chunk.len())?;
        if pending.len().saturating_add(chunk.len()) > MAX_PENDING_LINE_BYTES {
            return Err(AdapterError::InvalidResponse(format!(
                "the agent endpoint sent more than {MAX_PENDING_LINE_BYTES} bytes without a line terminator"
            )));
        }
        take_lines(&mut pending, &chunk, &mut consume)?;
    }

    if !pending.is_empty() {
        let line = std::str::from_utf8(&pending)
            .map_err(|error| AdapterError::InvalidResponse(error.to_string()))?;
        consume(line)?;
    }
    Ok(())
}

/// Add `chunk` to `pending` and pass every complete line to `consume`, without
/// its terminator. What follows the last terminator stays in `pending`.
fn take_lines(
    pending: &mut Vec<u8>,
    chunk: &[u8],
    consume: &mut impl FnMut(&str) -> Result<(), AdapterError>,
) -> Result<(), AdapterError> {
    // Only the new bytes can hold a terminator: the rest were searched when
    // they arrived. Searching the whole buffer for every chunk made a line
    // sent a few bytes at a time cost quadratic time (F26).
    let mut search_from = pending.len();
    pending.extend_from_slice(chunk);
    let mut start = 0;
    while let Some(found) = pending[search_from..]
        .iter()
        .position(|byte| *byte == b'\n')
    {
        let newline = search_from + found;
        let mut line = &pending[start..newline];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        let line = std::str::from_utf8(line)
            .map_err(|error| AdapterError::InvalidResponse(error.to_string()))?;
        consume(line)?;
        start = newline + 1;
        search_from = start;
    }
    // Remove the consumed lines once, not once per line.
    pending.drain(..start);
    Ok(())
}

/// Recognize a provider's "prompt too long" rejection and report the token
/// counts it gave us. OpenAI-compatible endpoints (OpenAI, vLLM, llama.cpp,
/// SGLang, Ollama's OpenAI shim) all answer this case with
/// `code: "context_length_exceeded"` and the numbers in the message text.
/// Unknown shapes stay plain `Http` errors: guessing at an overflow we cannot
/// confirm would retry a request that was rejected for another reason.
/// Smallest number we will accept as a token count. Below this, digits in an
/// error message belong to a model name ("qwen3:8b"), not to a window.
const MIN_PLAUSIBLE_CONTEXT_TOKENS: usize = 1024;

/// Recognize a provider's "prompt too long" rejection.
///
/// Returns `Some` as soon as the overflow is recognized, even when the token
/// counts cannot be read: recovering from the overflow matters more than
/// describing it. Unknown counts are reported as `None`.
///
/// The counts are *not* taken positionally. llama.cpp writes "Prompt length
/// 262159 exceeds the available context size of 262144", but OpenAI and vLLM
/// write "maximum context length is 32768 tokens. However, you requested
/// 33000 tokens" — limit first. Each count is read from the number after the
/// phrase that names it. Only when a phrase is missing do we fall back to the
/// two largest plausible numbers: an overflow means the prompt is larger than
/// the window, but a message may also carry a breakdown ("9000 in the
/// messages") that is larger than the window, which is why the anchored read
/// comes first.
fn context_overflow(body: &str) -> Option<(Option<usize>, Option<usize>)> {
    // Native Ollama errors are `{"error": "..."}`, a bare string rather than
    // an object; non-JSON bodies (see `read_bounded_error`, which truncates
    // large errors) and plain-text gateways are scanned as raw text.
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let error = parsed.as_ref().map(|value| &value["error"]);
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let message = error
        .and_then(|error| {
            error
                .get("message")
                .or(Some(error))
                .and_then(|v| v.as_str())
        })
        .unwrap_or(body);
    let recognized = code == "context_length_exceeded"
        || message.contains("context_length_exceeded")
        || message.contains("exceeds the available context size")
        || message.contains("exceeds the model's maximum context")
        || message.contains("maximum context length")
        // Ollama's own wording, e.g. "prompt is too long: 42000 tokens > 32768 maximum".
        || message.contains("prompt is too long");
    if !recognized {
        return None;
    }
    if let (Some(prompt), Some(available)) = (
        number_after(message, PROMPT_PHRASES),
        number_after(message, WINDOW_PHRASES),
    ) {
        return Some((Some(prompt), Some(available)));
    }
    let mut counts: Vec<usize> = message
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<usize>().ok())
        .filter(|tokens| *tokens >= MIN_PLAUSIBLE_CONTEXT_TOKENS)
        .collect();
    counts.sort_unstable_by(|a, b| b.cmp(a));
    // Providers repeat the limit (OpenAI restates it when splitting prompt and
    // completion tokens), and a repeated value is not a second measurement.
    counts.dedup();
    if counts.len() < 2 {
        return Some((None, None));
    }
    Some((Some(counts[0]), Some(counts[1])))
}

/// Phrases that precede the prompt's token count, lowercase.
const PROMPT_PHRASES: &[&str] = &["you requested", "prompt length", "resulted in"];
/// Phrases that precede the context window's token count, lowercase.
const WINDOW_PHRASES: &[&str] = &[
    "maximum context length is",
    "available context size of",
    "context window of",
];

/// The first number following any of `phrases` (matched case-insensitively).
fn number_after(message: &str, phrases: &[&str]) -> Option<usize> {
    let lower = message.to_ascii_lowercase();
    phrases.iter().find_map(|phrase| {
        let rest = &lower[lower.find(phrase)? + phrase.len()..];
        let digits: String = rest
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    })
}

/// Longest provider error text quoted back in an [`AdapterError`].
const MAX_QUOTED_ERROR_BYTES: usize = 2 * 1024;

/// An error object or string the provider sent inside an otherwise successful
/// stream. A context-overflow report keeps its own variant so the engine can
/// still compact and retry.
pub(crate) fn stream_error(error: &serde_json::Value) -> AdapterError {
    let body = serde_json::json!({ "error": error }).to_string();
    if let Some((prompt_tokens, available_tokens)) = context_overflow(&body) {
        return AdapterError::ContextOverflow {
            prompt_tokens,
            available_tokens,
        };
    }
    let mut quoted = error.to_string();
    if quoted.len() > MAX_QUOTED_ERROR_BYTES {
        let mut end = MAX_QUOTED_ERROR_BYTES;
        while !quoted.is_char_boundary(end) {
            end -= 1;
        }
        quoted.truncate(end);
        quoted.push('…');
    }
    AdapterError::StreamError(quoted)
}

/// Refuse to hand tool calls to the engine unless the provider finished the
/// response normally. A stream that ends without its completion marker, a
/// response cut off by the output limit, and one stopped by a content filter
/// can all carry tool calls whose arguments are truncated or were never meant
/// to run, so none of them may dispatch anything.
///
/// `finish_reason` is the provider's stated reason: OpenAI's `finish_reason`
/// or Ollama's `done_reason`. Text-only responses are not checked here; they
/// cannot cause effects.
pub(crate) fn require_dispatchable(
    complete: bool,
    finish_reason: Option<&str>,
    tool_calls: usize,
) -> Result<(), AdapterError> {
    if tool_calls == 0 {
        return Ok(());
    }
    let reason = if !complete {
        // A dropped connection, not the model's doing: the request may be
        // sent again.
        return Err(AdapterError::Interrupted(format!(
            "the response stream ended before the provider finished it; its {tool_calls} tool \
call(s) were not run"
        )));
    } else {
        match finish_reason {
            None | Some("stop" | "tool_calls" | "function_call") => return Ok(()),
            Some("length") => {
                return Err(AdapterError::ToolCallCutOff {
                    calls: tool_calls,
                    tool: None,
                });
            }
            Some("content_filter") => {
                "the response was stopped by the provider's content filter".to_owned()
            }
            Some(other) => format!("the response finished with reason {other:?}"),
        }
    };
    Err(AdapterError::InvalidResponse(format!(
        "{reason}; its {tool_calls} tool call(s) were not run"
    )))
}

fn stream_duration_error() -> AdapterError {
    AdapterError::Transport(format!(
        "the agent endpoint response exceeded {} seconds",
        MAX_STREAM_DURATION.as_secs()
    ))
}

fn account_response_bytes(total: &mut usize, chunk: usize) -> Result<(), AdapterError> {
    *total = total.saturating_add(chunk);
    if *total > MAX_STREAM_RESPONSE_BYTES {
        return Err(AdapterError::InvalidResponse(format!(
            "the agent endpoint response exceeds {MAX_STREAM_RESPONSE_BYTES} bytes"
        )));
    }
    Ok(())
}

async fn read_bounded_error(response: reqwest::Response) -> Result<String, AdapterError> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::with_capacity(MAX_ERROR_BODY_BYTES.min(8 * 1024));
    let mut truncated = false;
    while let Some(chunk) = tokio::time::timeout(STREAM_IDLE_TIMEOUT, stream.next())
        .await
        .map_err(|_| {
            AdapterError::Transport(format!(
                "no error-response data received for {} seconds",
                STREAM_IDLE_TIMEOUT.as_secs()
            ))
        })?
    {
        let chunk = chunk.map_err(|error| transport_error(&error))?;
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        let retained = remaining.min(chunk.len());
        body.extend_from_slice(&chunk[..retained]);
        if retained < chunk.len() {
            truncated = true;
            break;
        }
    }
    let mut body = String::from_utf8_lossy(&body).into_owned();
    if truncated {
        body.push_str("\n[error body truncated]");
    }
    Ok(body)
}

#[cfg(test)]
mod test_support {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    pub fn serve_once(
        content_type: &'static str,
        body: String,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            respond(socket, content_type, &body)
        });
        (format!("http://{address}"), handle)
    }

    /// Read the first request in full and close the connection without
    /// answering, as a connection that died while pooled does, then serve
    /// `body` on the next connection. Returns how many connections it saw.
    pub fn serve_after_dropping_first(
        content_type: &'static str,
        body: String,
    ) -> (String, thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            read_request(&mut first);
            drop(first);
            let (second, _) = listener.accept().unwrap();
            respond(second, content_type, &body);
            2
        });
        (format!("http://{address}"), handle)
    }

    fn respond(mut socket: TcpStream, content_type: &str, body: &str) -> String {
        let request = read_request(&mut socket);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).unwrap();
        request
    }

    /// Serve `connections` requests, one per connection: `body` to a
    /// request whose credential is `accepted`, and a 401 to any other.
    /// Returns the credential each request carried, from `authorization` or
    /// `x-api-key`.
    pub fn serve_checking_credential(
        accepted: &'static str,
        connections: usize,
        body: String,
    ) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let mut seen = Vec::new();
            // A caller that sends fewer requests than expected must fail its
            // assertion on what was seen, not wait here for ever.
            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while seen.len() < connections {
                let mut socket = match listener.accept() {
                    Ok((socket, _)) => socket,
                    Err(_) if std::time::Instant::now() < deadline => {
                        thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                socket.set_nonblocking(false).unwrap();
                let (headers, _) = read_request_parts(&mut socket);
                let credential = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        matches!(
                            name.to_ascii_lowercase().as_str(),
                            "authorization" | "x-api-key"
                        )
                        .then(|| value.trim().trim_start_matches("Bearer ").to_owned())
                    })
                    .unwrap_or_default();
                let response = if credential == accepted {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let error = r#"{"error":{"message":"expired token"}}"#;
                    format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
                        error.len()
                    )
                };
                socket.write_all(response.as_bytes()).unwrap();
                seen.push(credential);
            }
            seen
        });
        (format!("http://{address}"), handle)
    }

    /// Read one HTTP request and return its body.
    fn read_request(socket: &mut TcpStream) -> String {
        read_request_parts(socket).1
    }

    /// Read one HTTP request and return its header block and its body.
    fn read_request_parts(socket: &mut TcpStream) -> (String, String) {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let count = socket.read(&mut buffer).unwrap();
            request.extend_from_slice(&buffer[..count]);
            if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&request[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(str::trim)
                    .and_then(|value| value.parse::<usize>().ok())
            })
            .unwrap_or(0);
        while request.len() - header_end < content_length {
            let count = socket.read(&mut buffer).unwrap();
            request.extend_from_slice(&buffer[..count]);
        }
        let body =
            String::from_utf8(request[header_end..header_end + content_length].to_vec()).unwrap();
        (headers, body)
    }
}

#[cfg(test)]
mod line_tests {
    use super::*;

    /// The lines `take_lines` yields for `chunks`, and what is left pending.
    fn lines(chunks: &[&[u8]]) -> (Vec<String>, Vec<u8>) {
        let mut pending = Vec::new();
        let mut found = Vec::new();
        for chunk in chunks {
            take_lines(&mut pending, chunk, &mut |line| {
                found.push(line.to_owned());
                Ok(())
            })
            .unwrap();
        }
        (found, pending)
    }

    #[test]
    fn lines_are_the_same_however_the_bytes_are_divided() {
        let body = b"first\r\nsecond\n\n\r\nfourth line\nrest";
        let expected = ["first", "second", "", "", "fourth line"].map(str::to_owned);
        assert_eq!(lines(&[body]), (expected.to_vec(), b"rest".to_vec()));
        for size in 1..body.len() {
            let chunks = body.chunks(size).collect::<Vec<_>>();
            assert_eq!(
                lines(&chunks),
                (expected.to_vec(), b"rest".to_vec()),
                "in chunks of {size}"
            );
        }
        assert_eq!(lines(&[b"", b"a", b"", b"\n"]), (vec!["a".into()], vec![]));
    }

    #[test]
    fn f26_a_line_sent_a_few_bytes_at_a_time_is_read_in_linear_time() {
        // One megabyte in 16-byte chunks. Searching the whole pending line
        // for every chunk reads about 34 gigabytes; searching only the new
        // bytes reads one megabyte.
        let chunk = [b'x'; 16];
        let mut pending = Vec::new();
        let mut found = 0;
        let started = std::time::Instant::now();
        for _ in 0..(1024 * 1024 / chunk.len()) {
            take_lines(&mut pending, &chunk, &mut |_| {
                found += 1;
                Ok(())
            })
            .unwrap();
        }
        take_lines(&mut pending, b"\n", &mut |line| {
            assert_eq!(line.len(), 1024 * 1024);
            found += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(found, 1);
        assert!(pending.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod credential_tests {
    use super::test_support::serve_checking_credential;
    use super::*;
    use std::sync::{Arc, Mutex};
    use xshell_core::ChatMessage;

    /// Issues `token-1`, then `token-2` and so on after each rejection, up
    /// to `last`.
    struct Rotating {
        issued: Mutex<u32>,
        last: u32,
    }

    impl Rotating {
        fn new(last: u32) -> Arc<Self> {
            Arc::new(Self {
                issued: Mutex::new(0),
                last,
            })
        }

        fn issue(&self, reason: RefreshReason) -> IssuedCredential {
            let mut issued = self.issued.lock().unwrap();
            *issued += 1;
            IssuedCredential {
                value: format!("token-{issued}"),
                refreshed: Some(CredentialRefreshed {
                    profile: "gateway".into(),
                    reason,
                }),
            }
        }
    }

    #[async_trait]
    impl CredentialSource for Rotating {
        async fn current(&self) -> Result<IssuedCredential, AdapterError> {
            let issued = *self.issued.lock().unwrap();
            if issued == 0 {
                return Ok(self.issue(RefreshReason::Initial));
            }
            Ok(IssuedCredential {
                value: format!("token-{issued}"),
                refreshed: None,
            })
        }

        async fn after_rejection(
            &self,
            _rejected: &str,
        ) -> Result<Option<IssuedCredential>, AdapterError> {
            if *self.issued.lock().unwrap() >= self.last {
                return Ok(None);
            }
            Ok(Some(self.issue(RefreshReason::Rejected)))
        }
    }

    fn request() -> ChatRequest {
        ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new())
    }

    const OPENAI_BODY: &str =
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";

    fn anthropic_body() -> String {
        [
            r#"{"type":"message_start","message":{"id":"m","model":"m","usage":{"input_tokens":1,"output_tokens":1}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
            r#"{"type":"message_stop"}"#,
        ]
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
    }

    fn reasons(adapter: &mut dyn AgentAdapter) -> Vec<RefreshReason> {
        adapter
            .take_credential_refreshes()
            .into_iter()
            .map(|refreshed| refreshed.reason)
            .collect()
    }

    #[tokio::test]
    async fn a_rejected_credential_is_replaced_and_the_request_sent_again() {
        // OpenAI-compatible: a bearer token.
        let (base_url, server) = serve_checking_credential("token-2", 2, OPENAI_BODY.into());
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "m", None)
            .with_credential_source(Rotating::new(2));
        let response = adapter.chat_stream(request(), &mut |_| {}).await.unwrap();
        assert_eq!(response.content, "ok");
        assert_eq!(server.join().unwrap(), ["token-1", "token-2"]);
        assert_eq!(
            reasons(&mut adapter),
            [RefreshReason::Initial, RefreshReason::Rejected]
        );
        assert!(reasons(&mut adapter).is_empty(), "reported once");

        // The Responses API: the same bearer token.
        let body = "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n";
        let (base_url, server) = serve_checking_credential("token-2", 2, body.into());
        let mut adapter = OpenAiResponsesAdapter::new(base_url, "m", None)
            .with_credential_source(Rotating::new(2));
        let response = adapter.chat_stream(request(), &mut |_| {}).await.unwrap();
        assert_eq!(response.content, "ok");
        assert_eq!(server.join().unwrap(), ["token-1", "token-2"]);
        assert_eq!(
            reasons(&mut adapter),
            [RefreshReason::Initial, RefreshReason::Rejected]
        );

        // Anthropic: the x-api-key header by default.
        let (base_url, server) = serve_checking_credential("token-2", 2, anthropic_body());
        let mut adapter =
            AnthropicAdapter::new(base_url, "m", None).with_credential_source(Rotating::new(2));
        let response = adapter.chat_stream(request(), &mut |_| {}).await.unwrap();
        assert_eq!(response.content, "ok");
        assert_eq!(server.join().unwrap(), ["token-1", "token-2"]);
        assert_eq!(
            reasons(&mut adapter),
            [RefreshReason::Initial, RefreshReason::Rejected]
        );
    }

    #[tokio::test]
    async fn a_second_rejection_fails_the_request() {
        // The endpoint accepts neither credential. One replacement, then
        // the 401 is the answer: exactly two requests.
        let (base_url, server) = serve_checking_credential("other", 2, OPENAI_BODY.into());
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "m", None)
            .with_credential_source(Rotating::new(5));
        let error = adapter
            .chat_stream(request(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(
            matches!(error, AdapterError::Http { status: 401, .. }),
            "{error}"
        );
        assert_eq!(server.join().unwrap(), ["token-1", "token-2"]);

        let (base_url, server) = serve_checking_credential("other", 2, anthropic_body());
        let mut adapter =
            AnthropicAdapter::new(base_url, "m", None).with_credential_source(Rotating::new(5));
        let error = adapter
            .chat_stream(request(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(
            matches!(error, AdapterError::Http { status: 401, .. }),
            "{error}"
        );
        assert_eq!(server.join().unwrap(), ["token-1", "token-2"]);
    }

    #[tokio::test]
    async fn a_fixed_key_or_a_source_with_nothing_newer_is_not_retried() {
        let (base_url, server) = serve_checking_credential("other", 1, OPENAI_BODY.into());
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "m", Some("fixed".into()));
        let error = adapter
            .chat_stream(request(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(
            matches!(error, AdapterError::Http { status: 401, .. }),
            "{error}"
        );
        assert_eq!(server.join().unwrap(), ["fixed"]);

        let (base_url, server) = serve_checking_credential("other", 1, anthropic_body());
        let mut adapter =
            AnthropicAdapter::new(base_url, "m", None).with_credential_source(Rotating::new(1));
        let error = adapter
            .chat_stream(request(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(
            matches!(error, AdapterError::Http { status: 401, .. }),
            "{error}"
        );
        assert_eq!(server.join().unwrap(), ["token-1"]);
    }
}

#[cfg(test)]
mod transport_tests {
    use super::test_support::serve_after_dropping_first;
    use super::*;
    use xshell_core::ChatMessage;

    fn request() -> ChatRequest {
        ChatRequest::new(vec![ChatMessage::user("hello")], Vec::new())
    }

    #[tokio::test]
    async fn retries_once_when_the_connection_dies_before_a_response() {
        // A pooled connection that died while idle fails the next request at
        // once. A fresh connection succeeds, so the turn must not fail.
        let body =
            "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"}}]}\n\ndata: [DONE]\n\n";
        let (base_url, server) = serve_after_dropping_first("text/event-stream", body.into());
        let mut adapter = OpenAiCompatibleAdapter::new(base_url, "test-model", None);

        let response = adapter.chat_stream(request(), &mut |_| {}).await.unwrap();

        assert_eq!(response.content, "recovered");
        assert_eq!(server.join().unwrap(), 2, "exactly one retry");
    }

    #[tokio::test]
    async fn names_the_cause_of_a_connection_failure() {
        // Bind and release a port so nothing listens on it.
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut adapter = OpenAiCompatibleAdapter::new(format!("http://{address}"), "m", None);

        let error = adapter
            .chat_stream(request(), &mut |_| {})
            .await
            .unwrap_err()
            .to_string();

        // reqwest's own text stops at "error sending request for url"; the
        // reason it failed lives in the source chain and must reach the user.
        assert!(
            error.contains(&format!("could not connect to http://{address}/")),
            "missing phase and url: {error}"
        );
        assert!(
            error.to_ascii_lowercase().contains("refused"),
            "missing the underlying cause: {error}"
        );
        assert!(error.contains("retried once"), "missing the retry: {error}");
    }

    /// Answer the first request with a redirect to `location`.
    fn serve_redirect(location: String) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let mut request = Vec::new();
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
            }
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).unwrap();
        });
        (format!("http://{address}"), handle)
    }

    #[tokio::test]
    async fn f23_provider_redirects_are_not_followed() {
        // The redirect target is another loopback listener; following the
        // redirect would replay the request, bearer token included, to it.
        // It answers anything it receives, so a followed redirect fails the
        // assertions below instead of hanging the test.
        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target_address = target.local_addr().unwrap();
        let contacted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let contacted = std::sync::Arc::clone(&contacted);
            std::thread::spawn(move || {
                use std::io::Write;
                for mut socket in target.incoming().flatten() {
                    contacted.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = socket.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 14\r\nConnection: close\r\n\r\ndata: [DONE]\n\n",
                    );
                }
            });
        }
        let location = format!("http://{target_address}/v1/chat/completions");

        let (base_url, server) = serve_redirect(location.clone());
        let mut adapter =
            OpenAiCompatibleAdapter::new(base_url, "test-model", Some("secret-key".into()));
        let error = adapter
            .chat_stream(request(), &mut |_| {})
            .await
            .unwrap_err();
        server.join().unwrap();
        assert!(
            matches!(error, AdapterError::Http { status: 302, .. }),
            "a redirect must surface as the endpoint's error: {error}"
        );

        let (base_url, server) = serve_redirect(location);
        let mut adapter = OllamaAdapter::new(base_url, "test-model");
        let error = adapter
            .chat_stream(request(), &mut |_| {})
            .await
            .unwrap_err();
        server.join().unwrap();
        assert!(
            matches!(error, AdapterError::Http { status: 302, .. }),
            "a redirect must surface as the endpoint's error: {error}"
        );

        assert!(
            !contacted.load(std::sync::atomic::Ordering::SeqCst),
            "the redirect target must never be contacted"
        );
    }

    #[tokio::test]
    async fn f23_api_key_is_refused_over_plain_http_to_a_remote_host() {
        // 192.0.2.0/24 is TEST-NET-1: nothing answers there, so the request
        // must be refused before any connection is attempted.
        let mut adapter = OpenAiCompatibleAdapter::new(
            "http://192.0.2.1:8080/v1",
            "test-model",
            Some("secret-key".into()),
        );
        let error = adapter
            .chat_stream(request(), &mut |_| {})
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(matches!(error, AdapterError::Unsupported(_)), "{text}");
        assert!(text.contains("plain http"), "{text}");
        assert!(!text.contains("secret-key"), "the key must not be echoed");
    }

    #[tokio::test]
    async fn f23_api_key_is_sent_over_plain_http_to_loopback() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
        let (base_url, server) = super::test_support::serve_once("text/event-stream", body.into());
        let mut adapter =
            OpenAiCompatibleAdapter::new(base_url, "test-model", Some("local-key".into()));
        let response = adapter.chat_stream(request(), &mut |_| {}).await.unwrap();
        server.join().unwrap();
        assert_eq!(response.content, "ok");
    }

    #[test]
    fn f23_credential_endpoints_need_https_or_loopback() {
        for allowed in [
            "https://api.openai.com",
            "https://openrouter.ai/api/v1",
            "http://localhost:8080/v1",
            "http://LOCALHOST",
            "http://127.0.0.1:11434",
            "http://127.1.2.3",
            "http://[::1]:8080",
        ] {
            assert!(check_credential_endpoint(allowed).is_ok(), "{allowed}");
        }
        for refused in [
            "http://api.openai.com",
            "http://192.168.1.10:8080/v1",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "http://[::ffff:203.0.113.1]",
            "ftp://127.0.0.1",
            "not a url",
        ] {
            assert!(check_credential_endpoint(refused).is_err(), "{refused}");
        }
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::*;

    #[test]
    fn recognizes_a_provider_context_overflow() {
        // The exact llama.cpp/vLLM-shaped rejection from the field.
        let body = r#"{"error":{"message":"Prompt length 262159 exceeds the available context size of 262144 tokens","type":"invalid_request_error","param":null,"code":"context_length_exceeded"}}"#;
        assert_eq!(
            context_overflow(body),
            Some((Some(262_159), Some(262_144))),
            "the provider's own token counts must survive the round trip"
        );
    }

    #[test]
    fn reads_openai_style_counts_limit_first() {
        // OpenAI and vLLM put the limit *first*. Taking the numbers in
        // reading order would report a prompt smaller than the window.
        let body = r#"{"error":{"message":"This model's maximum context length is 32768 tokens. However, you requested 33000 tokens in your messages.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
        assert_eq!(
            context_overflow(body),
            Some((Some(33_000), Some(32_768))),
            "the larger number is the prompt, whichever way round the sentence puts it"
        );
    }

    #[test]
    fn reads_openai_counts_when_the_limit_is_repeated() {
        // OpenAI restates the limit when splitting prompt and completion
        // tokens. The repeated value is not a second measurement.
        let body = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 8300 tokens (8000 in the messages, 300 in the completion).","code":"context_length_exceeded"}}"#;
        assert_eq!(
            context_overflow(body),
            Some((Some(8_300), Some(8_192))),
            "a repeated limit must not be read as the prompt size"
        );
    }

    #[test]
    fn reads_openai_counts_when_the_messages_alone_exceed_the_limit() {
        // The message breakdown (9000) is larger than the window (8192), so
        // "the two largest numbers" would report a 9000-token window.
        let body = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 10000 tokens (9000 in the messages, 1000 in the completion).","code":"context_length_exceeded"}}"#;
        assert_eq!(
            context_overflow(body),
            Some((Some(10_000), Some(8_192))),
            "each count is read from the phrase that names it"
        );
    }

    #[test]
    fn ignores_digits_in_model_names() {
        // "qwen3:8b" contributes 3 and 8; neither is a token count.
        let body = r#"{"error":{"message":"Prompt length 262159 for qwen3:8b exceeds the available context size","code":"context_length_exceeded"}}"#;
        assert_eq!(
            context_overflow(body),
            Some((None, None)),
            "model-name digits must not be read as token counts"
        );
    }

    #[test]
    fn recognizes_native_ollama_string_errors() {
        // Ollama answers with `{"error": "..."}`, a bare string, not an object.
        let body = r#"{"error":"prompt is too long: 42000 tokens > 32768 maximum"}"#;
        assert_eq!(
            context_overflow(body),
            Some((Some(42_000), Some(32_768))),
            "the bare-string error shape must still be recognized"
        );
    }

    #[test]
    fn recognizes_overflow_in_a_truncated_body() {
        // read_bounded_error appends a truncation notice, which makes the
        // body invalid JSON. The overflow must survive that.
        let body = r#"{"error":{"message":"Prompt length 262190 exceeds the available context size of 262144 tokens"#;
        assert_eq!(
            context_overflow(body),
            Some((Some(262_190), Some(262_144))),
            "a truncated error body must not downgrade the overflow to a plain Http error"
        );
    }

    #[test]
    fn recognizes_overflow_when_the_counts_are_unreadable() {
        // The counts only describe the failure; recovering from it matters
        // more, so an unrecognized number layout still yields the variant.
        let body = r#"{"error":{"code":"context_length_exceeded","message":"Input is too long"}}"#;
        assert_eq!(
            context_overflow(body),
            Some((None, None)),
            "a recognized overflow is never dropped for want of numbers"
        );
    }

    #[test]
    fn ignores_unrelated_http_errors() {
        // Retrying these would re-send a request that was rejected for a
        // different reason entirely.
        for body in [
            r#"{"error":{"message":"invalid api key","code":"invalid_api_key"}}"#,
            r#"{"error":{"message":"model not loaded"}}"#,
            "upstream gateway timeout",
            "",
        ] {
            assert_eq!(
                context_overflow(body),
                None,
                "must not treat {body:?} as a context overflow"
            );
        }
    }

    #[test]
    fn total_response_budget_applies_across_newline_terminated_chunks() {
        let mut total = 0;
        account_response_bytes(&mut total, MAX_STREAM_RESPONSE_BYTES).unwrap();
        let error = account_response_bytes(&mut total, 1).unwrap_err();
        assert!(matches!(error, AdapterError::InvalidResponse(_)));
    }
}
