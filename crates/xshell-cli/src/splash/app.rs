//! The welcome screen's states and keys, without any terminal or network:
//! keys and probe results go in, actions for the caller come out.

use super::probe::{Discovery, ModelInfo, ServerKind};
use super::term::Key;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    /// The window xshell will use, when the profile sets one.
    pub context_tokens: Option<usize>,
    pub key: Option<String>,
}

/// A saved chat the session service holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chat {
    pub name: String,
    pub model: String,
    pub cwd: String,
    pub last_active_unix_ms: u64,
}

#[derive(Debug, Clone)]
pub enum Status {
    Checking,
    Online {
        latency: Duration,
        kind: ServerKind,
        info: ModelInfo,
        /// The model is not among those the server lists.
        missing: bool,
    },
    Offline(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Unconnected,
    Connected,
    AddModel,
    /// Choosing a saved chat to resume.
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Endpoint,
    Model,
    Key,
}

#[derive(Debug, Clone, Default)]
pub struct Form {
    pub endpoint: String,
    pub model: String,
    pub key: String,
    pub found: Option<Discovery>,
    pub choice: usize,
    pub busy: Option<String>,
    pub note: Option<(String, bool)>,
}

/// What the caller should do after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    /// Leave the welcome screen and start the shell in a new chat.
    Start,
    /// Leave the welcome screen and resume this saved chat.
    Resume(String),
    /// Leave xshell.
    Quit,
    /// Check the profile's server.
    Check(Profile),
    /// Look for a server at the endpoint.
    Discover {
        endpoint: String,
        key: Option<String>,
    },
    /// Inspect, test and save the chosen model.
    Finish {
        found: Box<Discovery>,
        model: String,
        key: Option<String>,
    },
}

pub struct App {
    pub view: View,
    pub field: Field,
    pub form: Form,
    pub profile: Option<Profile>,
    pub status: Status,
    /// Shown under the status once a model has been saved.
    pub saved: Option<String>,
    /// Saved chats, newest first.
    pub chats: Vec<Chat>,
    /// The chat chosen on the resume list.
    pub pick: usize,
    back_to: View,
}

impl App {
    pub fn new(profile: Option<Profile>, mut chats: Vec<Chat>) -> (Self, Action) {
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.last_active_unix_ms));
        let view = if profile.is_some() {
            View::Connected
        } else {
            View::Unconnected
        };
        let action = profile.clone().map_or(Action::None, Action::Check);
        (
            Self {
                view,
                field: Field::Endpoint,
                form: Form::default(),
                profile,
                status: Status::Checking,
                saved: None,
                chats,
                pick: 0,
                back_to: view,
            },
            action,
        )
    }

    pub fn online(&self) -> bool {
        self.view == View::Connected && matches!(self.status, Status::Online { missing: false, .. })
    }

    pub fn open_form(&mut self) {
        self.back_to = self.view;
        self.view = View::AddModel;
        self.field = Field::Endpoint;
        self.form = Form::default();
    }

    fn open_resume(&mut self) -> Action {
        if !self.chats.is_empty() {
            self.back_to = self.view;
            self.view = View::Resume;
            self.pick = 0;
        }
        Action::None
    }

    pub fn key(&mut self, key: Key) -> Action {
        if matches!(key, Key::CtrlC) {
            return Action::Quit;
        }
        match self.view {
            View::Unconnected => match key {
                Key::Enter => {
                    self.open_form();
                    Action::None
                }
                Key::Esc => Action::Start,
                Key::CtrlD => Action::Quit,
                Key::Char('r') => self.open_resume(),
                _ => Action::None,
            },
            View::Resume => match key {
                Key::Esc => {
                    self.view = self.back_to;
                    Action::None
                }
                Key::Up | Key::BackTab => {
                    self.pick = self.pick.saturating_sub(1);
                    Action::None
                }
                Key::Down | Key::Tab => {
                    self.pick = (self.pick + 1).min(self.chats.len().saturating_sub(1));
                    Action::None
                }
                Key::Enter => self
                    .chats
                    .get(self.pick)
                    .map_or(Action::None, |chat| Action::Resume(chat.name.clone())),
                Key::CtrlD => Action::Quit,
                _ => Action::None,
            },
            View::Connected => match key {
                Key::Enter | Key::Esc => Action::Start,
                Key::CtrlD | Key::Char('q') => Action::Quit,
                Key::Char('r') => self.open_resume(),
                Key::Char('c') => match &self.profile {
                    Some(profile) => {
                        self.status = Status::Checking;
                        Action::Check(profile.clone())
                    }
                    None => Action::None,
                },
                Key::Char('a') => {
                    self.open_form();
                    Action::None
                }
                _ => Action::None,
            },
            View::AddModel => self.form_key(key),
        }
    }

    fn field_text(&mut self) -> &mut String {
        match self.field {
            Field::Endpoint => &mut self.form.endpoint,
            Field::Model => &mut self.form.model,
            Field::Key => &mut self.form.key,
        }
    }

    fn key_text(&self) -> Option<String> {
        let key = self.form.key.trim();
        (!key.is_empty()).then(|| key.to_owned())
    }

    fn form_key(&mut self, key: Key) -> Action {
        if self.form.busy.is_some() {
            return if key == Key::Esc {
                // The probe's result is dropped when it arrives.
                self.form.busy = None;
                Action::None
            } else {
                Action::None
            };
        }
        match key {
            Key::Esc => {
                self.view = self.back_to;
                Action::None
            }
            Key::Up | Key::BackTab if key == Key::Up || self.field != Field::Model => {
                self.field = match self.field {
                    Field::Endpoint => Field::Endpoint,
                    Field::Model => Field::Endpoint,
                    Field::Key => Field::Model,
                };
                Action::None
            }
            Key::Down => {
                self.field = match self.field {
                    Field::Endpoint => Field::Model,
                    _ => Field::Key,
                };
                Action::None
            }
            Key::Tab | Key::BackTab if self.field == Field::Model => {
                if let Some(found) = &self.form.found
                    && !found.models.is_empty()
                {
                    let count = found.models.len();
                    self.form.choice = if key == Key::Tab {
                        (self.form.choice + 1) % count
                    } else {
                        (self.form.choice + count - 1) % count
                    };
                    self.form.model = found.models[self.form.choice].clone();
                }
                Action::None
            }
            Key::Tab => self.form_key(Key::Down),
            Key::Backspace => {
                self.field_text().pop();
                self.invalidate_found();
                Action::None
            }
            Key::CtrlU => {
                self.field_text().clear();
                self.invalidate_found();
                Action::None
            }
            Key::Char(ch) => {
                self.field_text().push(ch);
                self.invalidate_found();
                Action::None
            }
            Key::Enter => self.form_enter(),
            _ => Action::None,
        }
    }

    /// A changed endpoint needs looking up again.
    fn invalidate_found(&mut self) {
        if self.field == Field::Endpoint {
            self.form.found = None;
        }
        self.form.note = None;
    }

    fn form_enter(&mut self) -> Action {
        match self.field {
            Field::Endpoint => {
                if self.form.endpoint.trim().is_empty() {
                    self.form.note = Some((
                        "Type the server's address, such as localhost or 100.101.7.3".into(),
                        true,
                    ));
                    return Action::None;
                }
                self.discover()
            }
            Field::Model => {
                if self.form.found.is_none() {
                    return self.discover();
                }
                if self.form.model.trim().is_empty() {
                    self.form.note =
                        Some(("Choose a model with tab, or type its name".into(), true));
                    return Action::None;
                }
                self.field = Field::Key;
                Action::None
            }
            Field::Key => {
                let Some(found) = self.form.found.clone() else {
                    return self.discover();
                };
                let model = self.form.model.trim().to_owned();
                if model.is_empty() {
                    self.field = Field::Model;
                    return Action::None;
                }
                self.form.busy = Some(format!("Testing {model}…"));
                self.form.note = None;
                Action::Finish {
                    found: Box::new(found),
                    model,
                    key: self.key_text(),
                }
            }
        }
    }

    fn discover(&mut self) -> Action {
        self.form.busy = Some("Looking for a model server…".into());
        self.form.note = None;
        Action::Discover {
            endpoint: self.form.endpoint.trim().to_owned(),
            key: self.key_text(),
        }
    }

    /// A server was found, or not.
    pub fn discovered(&mut self, result: Result<Discovery, (String, bool)>) {
        if self.form.busy.take().is_none() || self.view != View::AddModel {
            return;
        }
        match result {
            Ok(found) => {
                let count = found.models.len();
                self.form.note = Some((
                    format!(
                        "Found {} · {count} model{} · tab to choose",
                        found.kind.label(),
                        if count == 1 { "" } else { "s" }
                    ),
                    false,
                ));
                let keep = found
                    .models
                    .iter()
                    .position(|model| *model == self.form.model);
                self.form.choice = keep.unwrap_or(0);
                if keep.is_none() {
                    self.form.model = found.models.first().cloned().unwrap_or_default();
                }
                self.form.found = Some(found);
                self.field = Field::Model;
            }
            Err((reason, key_needed)) => {
                self.form.note = Some((reason, true));
                if key_needed {
                    self.field = Field::Key;
                }
            }
        }
    }

    /// The model was tested and saved, or not.
    pub fn finished(&mut self, result: Result<(Profile, String, Status), (String, bool)>) {
        if self.form.busy.take().is_none() || self.view != View::AddModel {
            return;
        }
        match result {
            Ok((profile, saved, status)) => {
                self.profile = Some(profile);
                self.status = status;
                self.saved = Some(saved);
                self.view = View::Connected;
            }
            Err((reason, key_needed)) => {
                self.form.note = Some((reason, true));
                if key_needed {
                    self.field = Field::Key;
                }
            }
        }
    }

    pub fn checked(&mut self, name: &str, status: Status) {
        if self
            .profile
            .as_ref()
            .is_some_and(|profile| profile.name == name)
        {
            self.status = status;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found() -> Discovery {
        Discovery {
            kind: ServerKind::Ollama,
            root: "http://h:11434".into(),
            models: vec!["a".into(), "b".into(), "c".into()],
            latency: Duration::from_millis(5),
        }
    }

    fn profile() -> Profile {
        Profile {
            name: "h".into(),
            provider: "ollama".into(),
            model: "a".into(),
            base_url: "http://h:11434".into(),
            context_tokens: None,
            key: None,
        }
    }

    #[test]
    fn unconnected_offers_setup_or_the_shell() {
        let (mut app, action) = App::new(None, Vec::new());
        assert_eq!(action, Action::None);
        assert_eq!(app.view, View::Unconnected);
        assert_eq!(app.key(Key::Esc), Action::Start);
        app.key(Key::Enter);
        assert_eq!(app.view, View::AddModel);
        assert_eq!(app.key(Key::Esc), Action::None);
        assert_eq!(app.view, View::Unconnected);
        assert_eq!(app.key(Key::CtrlC), Action::Quit);
    }

    #[test]
    fn enter_three_times_finds_chooses_and_saves() {
        let (mut app, _) = App::new(None, Vec::new());
        app.key(Key::Enter);
        for ch in "h".chars() {
            app.key(Key::Char(ch));
        }
        assert!(matches!(app.key(Key::Enter), Action::Discover { .. }));
        assert_eq!(
            app.key(Key::Char('x')),
            Action::None,
            "keys wait while busy"
        );
        app.discovered(Ok(found()));
        assert_eq!(app.field, Field::Model);
        assert_eq!(app.form.model, "a");
        app.key(Key::Tab);
        app.key(Key::Tab);
        assert_eq!(app.form.model, "c");
        app.key(Key::BackTab);
        assert_eq!(app.form.model, "b");
        assert_eq!(app.key(Key::Enter), Action::None);
        assert_eq!(app.field, Field::Key);
        let Action::Finish { model, key, .. } = app.key(Key::Enter) else {
            panic!("expected Finish");
        };
        assert_eq!((model.as_str(), key), ("b", None));
        let status = Status::Online {
            latency: Duration::from_millis(18),
            kind: ServerKind::Ollama,
            info: ModelInfo::default(),
            missing: false,
        };
        app.finished(Ok((profile(), "saved".into(), status)));
        assert_eq!(app.view, View::Connected);
        assert!(app.online());
        assert_eq!(app.key(Key::Enter), Action::Start);
    }

    #[test]
    fn a_server_that_wants_a_key_moves_to_the_key() {
        let (mut app, _) = App::new(None, Vec::new());
        app.key(Key::Enter);
        app.key(Key::Char('h'));
        app.key(Key::Enter);
        app.discovered(Err(("the server wants an API key".into(), true)));
        assert_eq!(app.field, Field::Key);
        app.key(Key::Char('k'));
        assert_eq!(
            app.key(Key::Enter),
            Action::Discover {
                endpoint: "h".into(),
                key: Some("k".into())
            }
        );
    }

    #[test]
    fn connected_checks_on_start_and_on_r() {
        let (mut app, action) = App::new(Some(profile()), Vec::new());
        assert_eq!(action, Action::Check(profile()));
        assert!(!app.online());
        app.checked("h", Status::Offline("cannot connect".into()));
        assert!(!app.online());
        assert_eq!(app.key(Key::Char('c')), Action::Check(profile()));
        assert_eq!(app.key(Key::Char('r')), Action::None, "no saved chats");
        assert_eq!(app.view, View::Connected);
        app.key(Key::Char('a'));
        assert_eq!(app.view, View::AddModel);
        app.key(Key::Esc);
        assert_eq!(app.view, View::Connected);
    }

    #[test]
    fn r_lists_saved_chats_newest_first_and_resumes_one() {
        let chat = |name: &str, at| Chat {
            name: name.into(),
            model: "m".into(),
            cwd: "~".into(),
            last_active_unix_ms: at,
        };
        let (mut app, _) = App::new(Some(profile()), vec![chat("old", 1), chat("new", 9)]);
        app.key(Key::Char('r'));
        assert_eq!(app.view, View::Resume);
        assert_eq!(app.chats[0].name, "new");
        app.key(Key::Down);
        app.key(Key::Down);
        assert_eq!(app.key(Key::Enter), Action::Resume("old".into()));
        app.key(Key::Esc);
        assert_eq!(app.view, View::Connected);
        assert_eq!(app.key(Key::Enter), Action::Start);
    }
}
