//! Recaps: once a session has sat idle for a while, or a turn has run that
//! long, the daemon asks a model what it is about and keeps the answer with
//! the session, so whoever looks at it (the chat, `//sessions`) sees at a
//! glance what is going on (docs/recap.md).
//!
//! The request is the session's own conversation as its turns sent it (same
//! system prompt, messages and tools), with the running turn's progress and
//! the recap question after it, so a server that caches prompt prefixes
//! (vLLM, Anthropic) answers from what it already holds.
//!
//! Configured under `[agent]`, which the client reads too:
//!
//! ```toml
//! [agent]
//! recap = "primary"   # the session's own model (default), a profile name, or "off"
//! recap_after = "5m"
//! ```

use crate::credentials::{ConfiguredModel, CredentialRoutes};
use crate::{ModelBinding, SessionRecap, SessionRegistry};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use xshell_core::{ChatMessage, ChatRequest, MessageRole};

/// The `[agent]` keys the daemon reads; the rest of the table is the
/// client's.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RecapConfig {
    #[serde(default)]
    pub recap: Option<String>,
    #[serde(default)]
    pub recap_after: Option<String>,
}

/// Which model writes recaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecapModel {
    Off,
    /// The session's own model.
    Primary,
    /// A model profile from the configuration.
    Profile(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecapSettings {
    pub model: RecapModel,
    pub after: Duration,
}

/// The default wait: five minutes idle, or five minutes into a turn.
pub const DEFAULT_RECAP_AFTER: Duration = Duration::from_secs(5 * 60);

/// `30s`, `10m`, `2h`; a bare number is seconds.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    let (number, unit) = text
        .find(|ch: char| !ch.is_ascii_digit())
        .map_or((text, ""), |at| text.split_at(at));
    let value: u64 = number
        .parse()
        .with_context(|| format!("{text:?} is not a duration such as 10m"))?;
    let seconds = match unit.trim() {
        "" | "s" => value,
        "m" => value * 60,
        "h" => value * 3600,
        "d" => value * 86_400,
        _ => bail!("{text:?} is not a duration such as 10m"),
    };
    Ok(Duration::from_secs(seconds))
}

impl RecapConfig {
    pub fn settings(&self) -> Result<RecapSettings> {
        let model = match self.recap.as_deref().map(str::trim) {
            None | Some("" | "primary") => RecapModel::Primary,
            Some("off") => RecapModel::Off,
            Some(profile) => RecapModel::Profile(profile.to_owned()),
        };
        let after = match &self.recap_after {
            Some(text) => parse_duration(text).context("[agent] recap_after")?,
            None => DEFAULT_RECAP_AFTER,
        };
        if after < Duration::from_secs(60) {
            bail!("[agent] recap_after must be at least a minute");
        }
        Ok(RecapSettings { model, after })
    }
}

/// A session the worker may recap.
pub struct Candidate {
    pub session_id: String,
    pub model: ModelBinding,
    pub history: Vec<ChatMessage>,
    pub last_active_ms: u64,
    pub recap: Option<SessionRecap>,
    pub descriptor: crate::SessionDescriptor,
}

/// What the model is asked, after the conversation. It comes from xshell,
/// not the person, and asks for no tools.
const INSTRUCTIONS: &str = "[From xshell, not the person: a recap request. Do not call any \
tool and do not continue the task.] Write a recap of this conversation so someone looking \
at it later knows at once what is going on. Answer with exactly two lines and nothing else:\n\
TITLE: what is being done, in at most five words, like \"Designing the xshell recap\"\n\
SUMMARY: one sentence, at most 25 words, saying more: the goal and where it stands.\n\
Write plainly, no quotes, no markdown.";

/// Whether `candidate` is due a recap now: idle `after_ms` with more said
/// since its last recap, or a turn running `after_ms` since it started or
/// since the last recap, whichever is later.
pub fn due(candidate: &Candidate, busy: bool, now_ms: u64, after_ms: u64) -> bool {
    due_at(
        candidate.last_active_ms,
        candidate.recap.as_ref(),
        candidate.history.len(),
        busy,
        now_ms,
        after_ms,
    )
}

fn due_at(
    last_active_ms: u64,
    recap: Option<&SessionRecap>,
    messages: usize,
    busy: bool,
    now_ms: u64,
    after_ms: u64,
) -> bool {
    if busy {
        let since = recap.map_or(last_active_ms, |recap| {
            recap.made_at_unix_ms.max(last_active_ms)
        });
        return now_ms.saturating_sub(since) >= after_ms;
    }
    now_ms.saturating_sub(last_active_ms) >= after_ms
        && recap.is_none_or(|recap| recap.messages != messages)
}

/// How much of the conversation is sent: its latest text, not tool output.
const RECAP_CONTEXT_CHARS: usize = 12_000;

/// The conversation as text: who said what, most recent last, within
/// `RECAP_CONTEXT_CHARS`. For a model that cannot take the history as it is.
#[cfg_attr(not(test), allow(dead_code))]
fn transcript(history: &[ChatMessage]) -> String {
    let mut parts = Vec::new();
    let mut used = 0;
    for message in history.iter().rev() {
        let who = match message.role {
            MessageRole::User => "Person",
            MessageRole::Assistant => "Assistant",
            MessageRole::Tool | MessageRole::System => continue,
        };
        let text = message.content.trim();
        if text.is_empty() {
            continue;
        }
        let text: String = text.chars().take(2_000).collect();
        used += text.len();
        if used > RECAP_CONTEXT_CHARS && !parts.is_empty() {
            break;
        }
        parts.push(format!("{who}: {text}"));
    }
    parts.reverse();
    parts.join("\n\n")
}

/// The words after `label` on its line, cleaned up.
fn field(text: &str, label: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim().trim_start_matches(['*', '#', '-', ' ']);
        let rest = line
            .get(..label.len())
            .filter(|head| head.eq_ignore_ascii_case(label))
            .map(|_| &line[label.len()..])?;
        let value = rest
            .trim_start_matches([':', ' ', '*'])
            .trim()
            .trim_matches(['"', '*', '`'])
            .trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

/// A model's answer as a recap: the title cut to five words, both parts
/// one line each. Reasoning a model writes into its answer is skipped.
pub fn parse_recap(answer: &str, made_at_unix_ms: u64, messages: usize) -> Option<SessionRecap> {
    let answer = match answer.rfind("</think>") {
        Some(end) => &answer[end + "</think>".len()..],
        None => answer,
    };
    let title = field(answer, "TITLE")?;
    let summary = field(answer, "SUMMARY")?;
    let mut title: String = title
        .split_whitespace()
        .take(5)
        .collect::<Vec<_>>()
        .join(" ");
    let summary: String = xshell_core::text::strip_terminal_controls(&summary)
        .chars()
        .filter(|ch| !ch.is_control())
        .take(300)
        .collect();
    title = xshell_core::text::strip_terminal_controls(&title)
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim_end_matches(['.', ':'])
        .to_owned();
    if title.is_empty() || summary.is_empty() {
        return None;
    }
    Some(SessionRecap {
        title,
        summary,
        made_at_unix_ms,
        messages,
    })
}

/// The model to ask for one session's recap.
fn binding_for(
    settings: &RecapSettings,
    session: &ModelBinding,
    models: &BTreeMap<String, ConfiguredModel>,
) -> Option<ModelBinding> {
    match &settings.model {
        RecapModel::Off => None,
        RecapModel::Primary => Some(session.clone()),
        RecapModel::Profile(name) => {
            let profile = models.get(name)?;
            let mut binding = session.clone();
            binding.profile_name = Some(name.clone());
            binding.provider = profile.provider.clone();
            binding.model = profile.model.clone().unwrap_or_default();
            binding.base_url = profile.base_url.clone().unwrap_or_default();
            binding.api_key_env = profile.api_key_env.clone();
            Some(binding)
        }
    }
}

/// `binding` for a recap request: with thinking off, as a two-line answer
/// needs no reasoning, and everything else as the session's turns send it,
/// so the server's prefix cache still serves the conversation. Anthropic
/// is left as it is: there a change of thinking settings invalidates the
/// cached messages, which would cost more than the thinking saves.
fn without_thinking(binding: &ModelBinding) -> ModelBinding {
    let mut binding = binding.clone();
    if binding.provider != "anthropic" {
        binding.think = Some(xshell_core::ThinkLevel::Off);
    }
    binding
}

/// Ask `binding`'s model for a recap of `history` (and `progress`, the
/// running turn's work so far). The conversation is sent as its turns sent
/// it, with `tools`, so a prefix cache serves it; if the model calls a tool
/// instead of answering, it is asked once more without tools.
fn ask(
    binding: &ModelBinding,
    routes: &CredentialRoutes,
    history: &[ChatMessage],
    progress: &[ChatMessage],
    tools: Vec<xshell_core::ToolDefinition>,
) -> Result<String> {
    let config = crate::execution::adapter_config(&without_thinking(binding), routes);
    let mut adapter = xshell_execution::build_adapter(&config)?;
    let mut messages = history.to_vec();
    if messages
        .first()
        .is_none_or(|first| first.role != MessageRole::System)
    {
        messages.insert(
            0,
            ChatMessage::system("You are a helpful engineering assistant."),
        );
    }
    messages.extend(progress.iter().cloned());
    messages.push(ChatMessage::user(INSTRUCTIONS));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut tools = tools;
    for _ in 0..2 {
        let request = ChatRequest {
            messages: messages.clone(),
            tools: std::mem::take(&mut tools),
            images: Default::default(),
            context: None,
            idle_before: None,
        };
        let response = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(120),
                adapter.chat_stream(request, &mut |_| {}),
            )
            .await
        });
        match response {
            Ok(Ok(response))
                if response.tool_calls.is_empty() || !response.content.trim().is_empty() =>
            {
                return Ok(response.content);
            }
            // A tool call, not an answer: once more, with no tools offered.
            Ok(Ok(_)) => continue,
            Ok(Err(error)) => bail!("the recap model failed: {error}"),
            Err(_) => bail!("the recap model took too long"),
        }
    }
    bail!("the recap model called a tool instead of answering")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// What the recap worker needs from the daemon besides the registry: is a
/// session's turn or program running, what has the running turn done, and
/// which tools are its turns offered.
pub struct Probes {
    pub busy: Box<dyn Fn(&str) -> bool + Send>,
    pub progress: ProgressProbe,
    pub tools: ToolsProbe,
}

/// What a session's running turn has done so far, if one runs.
pub type ProgressProbe = Box<dyn Fn(&str) -> Option<Vec<ChatMessage>> + Send>;
/// The tools a session's turns are offered.
pub type ToolsProbe =
    Box<dyn Fn(&crate::SessionDescriptor) -> Vec<xshell_core::ToolDefinition> + Send>;

/// Check every minute (`XSHELL_RECAP_POLL_SECS` for tests) for sessions due
/// a recap, and write them one at a time.
pub fn start(
    registry: Arc<Mutex<SessionRegistry>>,
    routes: CredentialRoutes,
    models: BTreeMap<String, ConfiguredModel>,
    settings: RecapSettings,
    probes: Probes,
) {
    if settings.model == RecapModel::Off {
        return;
    }
    let poll = std::env::var("XSHELL_RECAP_POLL_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or(Duration::from_secs(60), Duration::from_secs);
    let spawned = std::thread::Builder::new()
        .name("xshelld-recap".into())
        .spawn(move || {
            // Sessions whose recap failed, and when: tried again only after
            // another wait, not every minute.
            let mut failed: BTreeMap<String, u64> = BTreeMap::new();
            loop {
                std::thread::sleep(poll);
                let now = now_ms();
                // Tests only: a recap after seconds, not minutes.
                let after = std::env::var("XSHELL_RECAP_AFTER_SECS")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .map_or(settings.after.as_millis() as u64, |seconds| seconds * 1000);
                let candidates = match registry.lock() {
                    Ok(registry) => registry.recap_candidates(),
                    Err(_) => return,
                };
                for candidate in candidates {
                    let busy = (probes.busy)(&candidate.session_id);
                    if !due(&candidate, busy, now, after)
                        || failed
                            .get(&candidate.session_id)
                            .is_some_and(|at| now.saturating_sub(*at) < after)
                    {
                        continue;
                    }
                    let Some(binding) = binding_for(&settings, &candidate.model, &models) else {
                        continue;
                    };
                    let progress = if busy {
                        (probes.progress)(&candidate.session_id).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    // Something must have been said: in the history, or in
                    // the turn still running (whose messages join the
                    // history only when it ends).
                    let said = candidate
                        .history
                        .iter()
                        .chain(&progress)
                        .any(|message| message.role == MessageRole::User);
                    if !said {
                        continue;
                    }
                    let tools = (probes.tools)(&candidate.descriptor);
                    let messages = candidate.history.len();
                    let recap = ask(&binding, &routes, &candidate.history, &progress, tools)
                        .and_then(|answer| {
                            parse_recap(&answer, now_ms(), messages)
                                .context("the recap model's answer had no TITLE and SUMMARY")
                        });
                    match recap {
                        Ok(recap) => {
                            failed.remove(&candidate.session_id);
                            if let Ok(mut registry) = registry.lock()
                                && let Err(error) = registry.set_recap(&candidate.session_id, recap)
                            {
                                eprintln!("xshelld recap: {error:#}");
                            }
                        }
                        Err(error) => {
                            eprintln!("xshelld recap for {}: {error:#}", candidate.session_id);
                            failed.insert(candidate.session_id, now);
                        }
                    }
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("xshelld: cannot start recaps: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recap_is_asked_for_with_thinking_off() {
        let session = ModelBinding {
            profile_name: Some("local".into()),
            provider: "openai".into(),
            model: "qwen".into(),
            base_url: "http://127.0.0.1:8000/v1".into(),
            api_key_env: None,
            api_key_command: false,
            max_history_bytes: None,
            context_tokens: Some(32768),
            reserve_output_tokens: None,
            vision: true,
            max_images: None,
            anthropic: Default::default(),
            openai: Default::default(),
            think: Some(xshell_core::ThinkLevel::High),
            subagents: None,
        };
        let recap = without_thinking(&session);
        assert_eq!(recap.think, Some(xshell_core::ThinkLevel::Off));
        // Nothing else changes, so the prefix cache still hits.
        assert_eq!(
            ModelBinding {
                think: session.think,
                ..recap.clone()
            },
            session
        );
        let config = crate::execution::adapter_config(&recap, &CredentialRoutes::default());
        assert_eq!(config.think, Some(xshell_core::ThinkLevel::Off));
        // Unset becomes off too: the model's default may be to think.
        let unset = ModelBinding {
            think: None,
            ..session.clone()
        };
        assert_eq!(
            without_thinking(&unset).think,
            Some(xshell_core::ThinkLevel::Off)
        );
        let anthropic = ModelBinding {
            provider: "anthropic".into(),
            ..session
        };
        assert_eq!(without_thinking(&anthropic), anthropic);
    }

    #[test]
    fn answers_become_recaps() {
        let recap = parse_recap(
            "<think>hmm</think>\nTITLE: Designing the xshell recap feature now\n\
             SUMMARY: We're building idle recaps for xshell sessions.",
            7,
            4,
        )
        .unwrap();
        assert_eq!(recap.title, "Designing the xshell recap feature");
        assert_eq!(
            recap.summary,
            "We're building idle recaps for xshell sessions."
        );
        assert_eq!((recap.made_at_unix_ms, recap.messages), (7, 4));
        let recap = parse_recap(
            "**Title:** Fixing hive drift.\n**Summary:** Probes recalibrated.",
            0,
            1,
        )
        .unwrap();
        assert_eq!(recap.title, "Fixing hive drift");
        assert!(parse_recap("no idea", 0, 1).is_none());
        // Nothing a terminal would act on survives.
        let recap = parse_recap("TITLE: a\x1b[2Jb\nSUMMARY: c\x07d", 0, 1).unwrap();
        assert!(!recap.title.contains('\x1b') && !recap.summary.contains('\x07'));
    }

    #[test]
    fn settings_default_to_the_primary_model_after_ten_minutes() {
        let settings = RecapConfig::default().settings().unwrap();
        assert_eq!(settings.model, RecapModel::Primary);
        assert_eq!(settings.after, Duration::from_secs(300));
        let off = RecapConfig {
            recap: Some("off".into()),
            recap_after: Some("2h".into()),
        }
        .settings()
        .unwrap();
        assert_eq!(
            (off.model, off.after),
            (RecapModel::Off, Duration::from_secs(7200))
        );
        assert!(
            RecapConfig {
                recap: None,
                recap_after: Some("5s".into())
            }
            .settings()
            .is_err()
        );
    }

    #[test]
    fn idle_and_long_running_sessions_come_due() {
        let recap = |made_at_unix_ms, messages| SessionRecap {
            title: "t".into(),
            summary: "s".into(),
            made_at_unix_ms,
            messages,
        };
        let after = 300_000;
        // Idle: due after the wait, and not again until more is said.
        assert!(!due_at(1_000, None, 2, false, 200_000, after));
        assert!(due_at(1_000, None, 2, false, 301_000, after));
        assert!(!due_at(
            1_000,
            Some(&recap(301_000, 2)),
            2,
            false,
            900_000,
            after
        ));
        assert!(due_at(
            1_000,
            Some(&recap(301_000, 1)),
            2,
            false,
            900_000,
            after
        ));
        // Running: due after the wait into the turn, then every wait.
        assert!(!due_at(1_000, None, 2, true, 200_000, after));
        assert!(due_at(1_000, None, 2, true, 301_000, after));
        assert!(!due_at(
            1_000,
            Some(&recap(301_000, 2)),
            2,
            true,
            500_000,
            after
        ));
        assert!(due_at(
            1_000,
            Some(&recap(301_000, 2)),
            2,
            true,
            601_000,
            after
        ));
    }

    #[test]
    fn the_transcript_keeps_what_was_said_most_recent_last() {
        let history = vec![
            ChatMessage::system("be helpful"),
            ChatMessage::user("first"),
            ChatMessage::assistant("reply"),
            ChatMessage::user("second"),
        ];
        assert_eq!(
            transcript(&history),
            "Person: first\n\nAssistant: reply\n\nPerson: second"
        );
    }
}
