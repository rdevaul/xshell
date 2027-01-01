//! How hard a model thinks when nothing is set for it, where its server says
//! so. The answer is only shown, never sent, and nothing waits for it: it is
//! asked for in the background and used once it is there.

use crate::config::{ActiveModel, Provider};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

/// How long an answer, or none, stands before the server is asked again: it
/// may have been restarted with other settings.
const STANDS: Duration = Duration::from_secs(60);

/// A model on a server that may say.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Served {
    base_url: String,
    model: String,
    api_key_env: Option<String>,
}

#[derive(Debug, Clone)]
struct Answer {
    asked: Instant,
    level: Option<String>,
}

static RUNTIME: OnceLock<Handle> = OnceLock::new();
static ANSWERS: Mutex<Option<HashMap<Served, Answer>>> = Mutex::new(None);

impl Served {
    /// `None` for a provider that does not say.
    pub(crate) fn by(active: &ActiveModel) -> Option<Self> {
        (active.provider == Provider::Openai && !xshell_adapters::is_openai_host(&active.base_url))
            .then(|| Self {
                base_url: active.base_url.clone(),
                model: active.model.clone(),
                api_key_env: active.api_key_env.clone(),
            })
    }

    /// The level the server last said it uses.
    pub(crate) fn level(&self) -> Option<String> {
        let answers = ANSWERS.lock().ok()?;
        answers.as_ref()?.get(self)?.level.clone()
    }

    /// Ask the server, unless it was asked a moment ago. Only for a model
    /// of the person's own configuration: a session host's is that host's
    /// to talk to.
    pub(crate) fn ask(&self) {
        // A turn without a session host reads its keys on a thread outside
        // the runtime; the prompt before it was inside.
        let runtime = match Handle::try_current() {
            Ok(runtime) => RUNTIME.get_or_init(|| runtime),
            Err(_) => match RUNTIME.get() {
                Some(runtime) => runtime,
                None => return,
            },
        };
        if !self.due(Instant::now()) {
            return;
        }
        let served = self.clone();
        runtime.spawn(async move {
            // A key from a command is left out: asking is not worth running
            // the command for, and a server that wants it just refuses. So
            // is one the connection would not protect.
            let key = served
                .api_key_env
                .as_deref()
                .filter(|_| xshell_adapters::check_credential_endpoint(&served.base_url).is_ok())
                .and_then(|name| std::env::var(name).ok());
            // A server that does not answer keeps what it said before.
            if let Ok(level) =
                crate::splash::default_think(&served.base_url, &served.model, key.as_deref()).await
            {
                served.set(level);
            }
        });
    }

    /// Whether to ask now; if so, it counts as asked.
    fn due(&self, now: Instant) -> bool {
        let Ok(mut answers) = ANSWERS.lock() else {
            return false;
        };
        let answers = answers.get_or_insert_default();
        match answers.get_mut(self) {
            Some(answer) if now.duration_since(answer.asked) < STANDS => false,
            Some(answer) => {
                answer.asked = now;
                true
            }
            None => {
                let answer = Answer {
                    asked: now,
                    level: None,
                };
                answers.insert(self.clone(), answer);
                true
            }
        }
    }

    fn set(&self, level: Option<String>) {
        if let Ok(mut answers) = ANSWERS.lock()
            && let Some(answer) = answers.as_mut().and_then(|answers| answers.get_mut(self))
        {
            answer.level = level;
        }
    }
}

#[cfg(test)]
pub(crate) fn said(model: &str, level: &str) -> Served {
    let served = Served {
        base_url: "http://box:8000/v1".into(),
        model: model.into(),
        api_key_env: None,
    };
    served.due(Instant::now());
    served.set(Some(level.into()));
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_asked_again_after_a_while_and_keeps_its_answer_meanwhile() {
        let served = said("asked-again", "high");
        let now = Instant::now();
        assert!(!served.due(now));
        assert!(served.due(now + STANDS));
        assert!(!served.due(now + STANDS));
        assert_eq!(served.level().as_deref(), Some("high"));
        // Restarted without one.
        served.set(None);
        assert_eq!(served.level(), None);
    }
}
