//! Recaps: once a session has sat idle for a while, the daemon asks a model
//! what it is about and keeps the answer with the session, so whoever comes
//! back to it (the chat, `//sessions`, the welcome screen) sees at a glance
//! what was going on (docs/recap.md).
//!
//! Configured under `[agent]`, which the client reads too:
//!
//! ```toml
//! [agent]
//! recap = "primary"   # the session's own model (default), a profile name, or "off"
//! recap_after = "10m"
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

/// The default wait: ten idle minutes.
pub const DEFAULT_RECAP_AFTER: Duration = Duration::from_secs(10 * 60);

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

/// What the model is asked.
const INSTRUCTIONS: &str = "You write a recap of a conversation between a person and an \
engineering assistant in a terminal, so that someone returning to it later knows at once \
what was going on. Answer with exactly two lines and nothing else:\n\
TITLE: what is being done, in at most five words, like \"Designing the xshell recap\"\n\
SUMMARY: one sentence, at most 25 words, saying more: the goal and where it stands.\n\
Write plainly, no quotes, no markdown.";

/// How much of the conversation is sent: its latest text, not tool output.
const RECAP_CONTEXT_CHARS: usize = 12_000;

/// The conversation as the recap model sees it: who said what, most recent
/// last, within `RECAP_CONTEXT_CHARS`.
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

/// Ask `binding`'s model for a recap of `history`.
fn ask(
    binding: &ModelBinding,
    routes: &CredentialRoutes,
    history: &[ChatMessage],
) -> Result<String> {
    let config = crate::execution::adapter_config(binding, routes);
    let mut adapter = xshell_execution::build_adapter(&config)?;
    let request = ChatRequest {
        messages: vec![
            ChatMessage::system(INSTRUCTIONS),
            ChatMessage::user(format!(
                "The conversation so far:\n\n{}\n\nWrite the recap.",
                transcript(history)
            )),
        ],
        tools: Vec::new(),
        images: Default::default(),
        context: None,
        idle_before: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let response = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(120),
            adapter.chat_stream(request, &mut |_| {}),
        )
        .await
    });
    match response {
        Ok(Ok(response)) => Ok(response.content),
        Ok(Err(error)) => bail!("the recap model failed: {error}"),
        Err(_) => bail!("the recap model took too long"),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Check every minute (`XSHELL_RECAP_POLL_SECS` for tests) for sessions due
/// a recap, and write them one at a time. `busy` says whether a session has
/// a turn or a program running, which is not idle whatever the clock says.
pub fn start(
    registry: Arc<Mutex<SessionRegistry>>,
    routes: CredentialRoutes,
    models: BTreeMap<String, ConfiguredModel>,
    settings: RecapSettings,
    busy: impl Fn(&str) -> bool + Send + 'static,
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
            // another idle period, not every minute.
            let mut failed: BTreeMap<String, u64> = BTreeMap::new();
            loop {
                std::thread::sleep(poll);
                let now = now_ms();
                // Tests only: a recap after seconds, not minutes.
                let after = std::env::var("XSHELL_RECAP_AFTER_SECS")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .map_or(settings.after.as_millis() as u64, |seconds| seconds * 1000);
                let due = match registry.lock() {
                    Ok(registry) => registry.recap_due(now, after),
                    Err(_) => return,
                };
                for (session_id, session_model, history) in due {
                    if busy(&session_id)
                        || failed
                            .get(&session_id)
                            .is_some_and(|at| now.saturating_sub(*at) < after)
                    {
                        continue;
                    }
                    let Some(binding) = binding_for(&settings, &session_model, &models) else {
                        continue;
                    };
                    let recap = ask(&binding, &routes, &history).and_then(|answer| {
                        parse_recap(&answer, now_ms(), history.len())
                            .context("the recap model's answer had no TITLE and SUMMARY")
                    });
                    match recap {
                        Ok(recap) => {
                            failed.remove(&session_id);
                            if let Ok(mut registry) = registry.lock()
                                && let Err(error) = registry.set_recap(&session_id, recap)
                            {
                                eprintln!("xshelld recap: {error:#}");
                            }
                        }
                        Err(error) => {
                            eprintln!("xshelld recap for {session_id}: {error:#}");
                            failed.insert(session_id, now);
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
        assert_eq!(settings.after, DEFAULT_RECAP_AFTER);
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
