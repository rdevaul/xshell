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
    /// Choosing one of the saved model profiles.
    Models,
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
    /// Model servers found on this machine when the form opened.
    pub scan: Scan,
    /// Which of them fills the form.
    pub server: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Scan {
    #[default]
    Scanning,
    Done(Vec<Discovery>),
}

/// Where the setup is: three yes/no questions, then the session service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Run the agent's commands without asking?
    Auto,
    /// Ask before every command, whatever auto mode says?
    Security,
    /// Keep chats in the session service, `xshelld`?
    Sessions,
    /// Installing and starting `xshelld`.
    Starting,
    /// It did not start, most likely because macOS has not allowed it to
    /// run in the background yet; ⏎ opens the settings to allow it.
    Blocked(String),
    /// The settings are open; waiting for the daemon to answer.
    Waiting,
    /// It cannot be started from here: the reason, and esc to go on
    /// without sessions.
    Failed(String),
    /// Linux: the sudo password, to keep the daemon running after logout.
    Password,
    /// sudo is running.
    Lingering,
    /// Everything is answered.
    Done,
}

/// The setup shown once a model answers: auto mode, high security mode and
/// the session service, in that order, each defaulting to what ⏎ accepts.
#[derive(Debug, Clone)]
pub struct Setup {
    pub step: Step,
    pub auto: bool,
    pub high: bool,
    pub sessions: bool,
    /// The answer chosen on the current question.
    pub choice: bool,
    /// The daemon is running.
    pub daemon: bool,
    /// The daemon keeps running after logout (Linux).
    pub linger: bool,
    pub password: String,
    /// What went wrong with the last password.
    pub note: Option<String>,
    /// When the current step began, for its animation.
    pub since: std::time::Instant,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            step: Step::Auto,
            auto: false,
            high: false,
            sessions: false,
            choice: true,
            daemon: false,
            linger: false,
            password: String::new(),
            note: None,
            since: std::time::Instant::now(),
        }
    }
}

impl Setup {
    fn to(&mut self, step: Step) {
        self.step = step;
        self.since = std::time::Instant::now();
    }

    /// The default answer to each question: auto mode on, high security
    /// off, sessions on.
    fn default_for(step: &Step) -> bool {
        !matches!(step, Step::Security)
    }

    fn save(&self) -> Action {
        Action::Configure {
            auto: self.auto,
            high: self.high,
            sessions: self.sessions,
        }
    }

    pub fn key(&mut self, key: Key) -> Action {
        match (&self.step, key) {
            (Step::Auto | Step::Security | Step::Sessions, Key::Esc) => {
                // Skipped: what was answered stands, sessions stay off.
                self.sessions = false;
                self.to(Step::Done);
                self.save()
            }
            (
                Step::Auto | Step::Security | Step::Sessions,
                Key::Left | Key::Right | Key::Tab | Key::BackTab | Key::Up | Key::Down,
            ) => {
                self.choice = !self.choice;
                Action::None
            }
            (Step::Auto | Step::Security | Step::Sessions, Key::Char('y' | 'Y')) => {
                self.choice = true;
                self.key(Key::Enter)
            }
            (Step::Auto | Step::Security | Step::Sessions, Key::Char('n' | 'N')) => {
                self.choice = false;
                self.key(Key::Enter)
            }
            (Step::Auto, Key::Enter) => {
                self.auto = self.choice;
                self.to(Step::Security);
                self.choice = Self::default_for(&self.step);
                Action::None
            }
            (Step::Security, Key::Enter) => {
                self.high = self.choice;
                self.to(Step::Sessions);
                self.choice = Self::default_for(&self.step);
                Action::None
            }
            (Step::Sessions, Key::Enter) => {
                self.sessions = self.choice;
                self.to(if self.sessions {
                    Step::Starting
                } else {
                    Step::Done
                });
                self.save()
            }
            (Step::Blocked(_), Key::Enter) => {
                self.to(Step::Waiting);
                Action::OpenSettings
            }
            (Step::Failed(_), Key::Enter) => {
                self.to(Step::Starting);
                Action::Configure {
                    auto: self.auto,
                    high: self.high,
                    sessions: true,
                }
            }
            (Step::Starting | Step::Blocked(_) | Step::Waiting | Step::Failed(_), Key::Esc) => {
                // Go on without sessions; //new still starts a fresh chat.
                self.sessions = false;
                self.to(Step::Done);
                Action::StopWaiting {
                    auto: self.auto,
                    high: self.high,
                }
            }
            (Step::Password, Key::Esc) => {
                self.password.clear();
                self.note = None;
                self.to(Step::Done);
                Action::None
            }
            (Step::Password, Key::Enter) if !self.password.is_empty() => {
                self.note = None;
                self.to(Step::Lingering);
                Action::Linger(std::mem::take(&mut self.password))
            }
            (Step::Password, Key::Backspace) => {
                self.password.pop();
                Action::None
            }
            (Step::Password, Key::CtrlU) => {
                self.password.clear();
                Action::None
            }
            (Step::Password, Key::Char(ch)) => {
                self.password.push(ch);
                Action::None
            }
            (Step::Done, Key::Enter | Key::Esc) => Action::Start,
            (Step::Done, Key::CtrlD) => Action::Quit,
            _ => Action::None,
        }
    }

    /// The daemon answered (`Ok`, with whether systemd would stop it at
    /// logout), or did not start.
    pub fn daemon_started(&mut self, result: Result<bool, String>) {
        if !matches!(self.step, Step::Starting | Step::Waiting | Step::Blocked(_)) {
            return;
        }
        match result {
            Ok(needs_linger) => {
                self.daemon = true;
                self.to(if needs_linger {
                    Step::Password
                } else {
                    Step::Done
                });
            }
            // Waiting on the settings: keep waiting.
            Err(_) if self.step == Step::Waiting => {}
            Err(reason) if cfg!(target_os = "macos") => self.to(Step::Blocked(reason)),
            Err(reason) => self.to(Step::Failed(reason)),
        }
    }

    pub fn lingered(&mut self, result: Result<(), String>) {
        if self.step != Step::Lingering {
            return;
        }
        match result {
            Ok(()) => {
                self.linger = true;
                self.to(Step::Done);
            }
            Err(reason) => {
                self.note = Some(reason);
                self.to(Step::Password);
            }
        }
    }
}

/// An address as the form shows it: without `http://`.
pub fn shown_root(root: &str) -> String {
    root.strip_prefix("http://").unwrap_or(root).to_owned()
}

/// What the caller should do after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    /// Leave the welcome screen and start the shell in a new chat.
    Start,
    /// Leave the welcome screen and resume this saved chat.
    Resume(String),
    /// Make this saved profile the default and check it.
    UseProfile(Profile),
    /// Leave xshell, or the form alone ([`App::adding`]).
    Quit,
    /// Check the profile's server.
    Check(Profile),
    /// Look for model servers on this machine.
    Scan,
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
    /// Save the setup's answers, and with `sessions`, install and start
    /// `xshelld`.
    Configure {
        auto: bool,
        high: bool,
        sessions: bool,
    },
    /// Open the settings that let `xshelld` run, and wait for it.
    OpenSettings,
    /// Stop waiting for `xshelld` and save the setup with sessions off.
    StopWaiting {
        auto: bool,
        high: bool,
    },
    /// Run `sudo loginctl enable-linger` with this password.
    Linger(String),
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
    /// The model profiles saved in the configuration.
    pub profiles: Vec<Profile>,
    /// The profile chosen on the models list.
    pub model_pick: usize,
    back_to: View,
    /// The setup, while it is to be shown or is under way.
    pub setup: Option<Setup>,
    /// Only the form to add a model is shown (`//model add`): Esc leaves
    /// it, and the setup never follows.
    adding: bool,
    /// The profile the form saved, when only `adding`.
    pub added: Option<String>,
}

impl App {
    /// The form to add a model, on its own.
    pub fn add_model() -> (Self, Action) {
        let (mut app, _) = Self::new(None, Vec::new());
        app.adding = true;
        let first = app.open_form();
        (app, first)
    }

    pub fn adding(&self) -> bool {
        self.adding
    }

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
                profiles: Vec::new(),
                model_pick: 0,
                back_to: view,
                setup: None,
                adding: false,
                added: None,
            },
            action,
        )
    }

    pub fn online(&self) -> bool {
        self.view == View::Connected && matches!(self.status, Status::Online { missing: false, .. })
    }

    /// The setup replaces the model's details and keys once the model
    /// answers.
    pub fn in_setup(&self) -> bool {
        self.setup.is_some() && self.online()
    }

    pub fn open_form(&mut self) -> Action {
        self.back_to = self.view;
        self.view = View::AddModel;
        self.field = Field::Endpoint;
        self.form = Form::default();
        Action::Scan
    }

    /// Fill the form from server `index` of those found.
    fn use_server(&mut self, index: usize) {
        let Scan::Done(servers) = &self.form.scan else {
            return;
        };
        let Some(server) = servers.get(index).cloned() else {
            return;
        };
        let others = servers.len() - 1;
        let count = server.models.len();
        self.form.server = index;
        self.form.endpoint = shown_root(&server.root);
        self.form.model = server.models.first().cloned().unwrap_or_default();
        self.form.choice = 0;
        let mut note = format!(
            "Found {} on this machine · {count} model{}",
            server.kind.label(),
            if count == 1 { "" } else { "s" }
        );
        if others > 0 {
            note.push_str(&format!(
                " · {others} more server{} (tab on Endpoint)",
                if others == 1 { "" } else { "s" }
            ));
        }
        self.form.note = Some((note, false));
        self.form.found = Some(server);
        self.field = Field::Model;
    }

    /// The scan of this machine finished.
    pub fn scanned(&mut self, servers: Vec<Discovery>) {
        if self.view != View::AddModel || self.form.scan != Scan::Scanning {
            return;
        }
        let found = !servers.is_empty();
        self.form.scan = Scan::Done(servers);
        // Fill the form only if nothing has been typed yet.
        if found
            && self.form.endpoint.is_empty()
            && self.form.found.is_none()
            && self.form.busy.is_none()
        {
            self.use_server(0);
        }
    }

    fn open_models(&mut self) -> Action {
        if !self.profiles.is_empty() {
            self.back_to = self.view;
            self.view = View::Models;
            let current = self.profile.as_ref().map(|profile| profile.name.as_str());
            self.model_pick = self
                .profiles
                .iter()
                .position(|profile| Some(profile.name.as_str()) == current)
                .unwrap_or(0);
        }
        Action::None
    }

    /// The chosen profile is now the one in use.
    pub fn using(&mut self, profile: Profile, note: String) -> Action {
        self.profile = Some(profile.clone());
        self.status = Status::Checking;
        self.saved = Some(note);
        self.view = View::Connected;
        Action::Check(profile)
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
        if self.in_setup()
            && let Some(setup) = &mut self.setup
        {
            return setup.key(key);
        }
        match self.view {
            View::Unconnected => match key {
                Key::Enter => self.open_form(),
                Key::Esc => Action::Start,
                Key::CtrlD => Action::Quit,
                Key::Char('r') => self.open_resume(),
                Key::Char('m') => self.open_models(),
                _ => Action::None,
            },
            View::Models => match key {
                Key::Esc => {
                    self.view = self.back_to;
                    Action::None
                }
                Key::Up | Key::BackTab => {
                    self.model_pick = self.model_pick.saturating_sub(1);
                    Action::None
                }
                Key::Down | Key::Tab => {
                    self.model_pick =
                        (self.model_pick + 1).min(self.profiles.len().saturating_sub(1));
                    Action::None
                }
                Key::Enter => self
                    .profiles
                    .get(self.model_pick)
                    .cloned()
                    .map_or(Action::None, Action::UseProfile),
                Key::CtrlD => Action::Quit,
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
                Key::Char('m') => self.open_models(),
                Key::Char('c') => match &self.profile {
                    Some(profile) => {
                        self.status = Status::Checking;
                        Action::Check(profile.clone())
                    }
                    None => Action::None,
                },
                Key::Char('a') => self.open_form(),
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
            Key::Esc if self.adding => Action::Quit,
            Key::Esc => {
                self.view = self.back_to;
                Action::None
            }
            // The model list: ↑ ↓ choose, ↑ past the first goes back up.
            Key::Up | Key::Down
                if self.field == Field::Model
                    && self
                        .form
                        .found
                        .as_ref()
                        .is_some_and(|found| found.models.len() > 1)
                    && !(key == Key::Up && self.form.choice == 0) =>
            {
                let count = self
                    .form
                    .found
                    .as_ref()
                    .map_or(0, |found| found.models.len());
                self.form.choice = if key == Key::Up {
                    self.form.choice - 1
                } else {
                    (self.form.choice + 1).min(count - 1)
                };
                if let Some(found) = &self.form.found {
                    self.form.model = found.models[self.form.choice].clone();
                }
                Action::None
            }
            // Tab on the endpoint goes through the servers found here.
            Key::Tab | Key::BackTab
                if self.field == Field::Endpoint
                    && matches!(&self.form.scan, Scan::Done(servers) if servers.len() > 1) =>
            {
                let count = match &self.form.scan {
                    Scan::Done(servers) => servers.len(),
                    Scan::Scanning => 1,
                };
                let next = if key == Key::Tab {
                    (self.form.server + 1) % count
                } else {
                    (self.form.server + count - 1) % count
                };
                self.use_server(next);
                self.field = Field::Endpoint;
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
            Ok((profile, ..)) if self.adding => self.added = Some(profile.name),
            Ok((profile, saved, status)) => {
                self.profile = Some(profile);
                self.status = status;
                self.saved = Some(saved);
                self.view = View::Connected;
                // A model was just added: the setup follows.
                if self.setup.is_none() {
                    self.setup = Some(Setup::default());
                }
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

    #[test]
    fn the_setup_takes_three_enters_in_order() {
        let mut setup = Setup::default();
        assert_eq!(setup.step, Step::Auto);
        assert_eq!(setup.key(Key::Enter), Action::None);
        assert_eq!(setup.step, Step::Security);
        // High security defaults to no.
        assert!(!setup.choice);
        assert_eq!(setup.key(Key::Enter), Action::None);
        assert_eq!(setup.step, Step::Sessions);
        assert!(setup.choice);
        assert_eq!(
            setup.key(Key::Enter),
            Action::Configure {
                auto: true,
                high: false,
                sessions: true
            }
        );
        assert_eq!(setup.step, Step::Starting);
        setup.daemon_started(Ok(false));
        assert_eq!(setup.step, Step::Done);
        assert_eq!(setup.key(Key::Enter), Action::Start);
    }

    #[test]
    fn esc_skips_the_setup_with_sessions_off() {
        let mut setup = Setup::default();
        setup.key(Key::Enter);
        assert_eq!(
            setup.key(Key::Esc),
            Action::Configure {
                auto: true,
                high: false,
                sessions: false
            }
        );
        assert_eq!(setup.step, Step::Done);
    }

    #[test]
    fn answers_change_with_arrows_and_letters() {
        let mut setup = Setup::default();
        setup.key(Key::Right);
        assert!(!setup.choice);
        setup.key(Key::Enter);
        assert!(!setup.auto);
        setup.key(Key::Char('y'));
        assert!(setup.high);
        assert_eq!(setup.step, Step::Sessions);
        assert_eq!(
            setup.key(Key::Char('n')),
            Action::Configure {
                auto: false,
                high: true,
                sessions: false
            }
        );
    }

    #[test]
    fn a_daemon_that_does_not_start_can_be_skipped() {
        let mut setup = Setup {
            step: Step::Starting,
            sessions: true,
            ..Setup::default()
        };
        setup.daemon_started(Err("blocked".into()));
        assert!(matches!(setup.step, Step::Blocked(_) | Step::Failed(_)));
        assert!(matches!(setup.key(Key::Esc), Action::StopWaiting { .. }));
        assert_eq!(setup.step, Step::Done);
        assert!(!setup.sessions);
    }

    #[test]
    fn the_password_is_sent_once_and_forgotten() {
        let mut setup = Setup {
            step: Step::Starting,
            ..Setup::default()
        };
        setup.daemon_started(Ok(true));
        assert_eq!(setup.step, Step::Password);
        assert_eq!(setup.key(Key::Enter), Action::None);
        for ch in "pw".chars() {
            setup.key(Key::Char(ch));
        }
        assert_eq!(setup.key(Key::Enter), Action::Linger("pw".into()));
        assert!(setup.password.is_empty());
        setup.lingered(Err("That password was not accepted. Try again.".into()));
        assert_eq!(setup.step, Step::Password);
        assert!(setup.note.is_some());
        setup.key(Key::Char('x'));
        setup.key(Key::Enter);
        setup.lingered(Ok(()));
        assert_eq!(setup.step, Step::Done);
        assert!(setup.linger);
    }

    #[test]
    fn the_setup_waits_for_the_model() {
        let (mut app, _) = App::new(Some(profile()), Vec::new());
        app.setup = Some(Setup::default());
        // Checking: ⏎ still starts the chat as before.
        assert!(!app.in_setup());
        assert_eq!(app.key(Key::Enter), Action::Start);
    }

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
        assert_eq!(app.key(Key::Enter), Action::Scan);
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
        // A model just added: the setup follows, its first ⏎ answers auto.
        assert!(app.in_setup());
        assert_eq!(app.key(Key::Enter), Action::None);
        assert_eq!(
            app.setup.as_ref().map(|setup| &setup.step),
            Some(&Step::Security)
        );
    }

    #[test]
    fn the_form_on_its_own_adds_a_model_and_no_setup_follows() {
        let (mut app, first) = App::add_model();
        assert_eq!((app.view, first), (View::AddModel, Action::Scan));
        app.form.busy = Some("Testing".into());
        app.finished(Ok((profile(), String::new(), Status::Checking)));
        assert_eq!(app.added, Some(profile().name));
        assert!(app.setup.is_none() && !app.online());
        // Esc leaves it, once a check under way is dropped.
        let (mut app, _) = App::add_model();
        app.form.busy = Some("Testing".into());
        assert_eq!(app.key(Key::Esc), Action::None);
        assert_eq!(app.key(Key::Esc), Action::Quit);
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

    #[test]
    fn servers_found_here_fill_the_form_with_a_model_list() {
        let (mut app, _) = App::new(None, Vec::new());
        app.key(Key::Enter);
        let mut second = found();
        second.root = "http://127.0.0.1:8000/v1".into();
        second.kind = ServerKind::Vllm;
        app.scanned(vec![found(), second]);
        assert_eq!(app.field, Field::Model);
        assert_eq!(app.form.endpoint, "h:11434");
        assert!(app.form.note.as_ref().unwrap().0.contains("1 more server"));
        app.key(Key::Down);
        app.key(Key::Down);
        assert_eq!(app.form.model, "c");
        app.key(Key::Up);
        app.key(Key::Up);
        assert_eq!(app.form.model, "a");
        app.key(Key::Up);
        assert_eq!(app.field, Field::Endpoint, "up past the list");
        app.key(Key::Tab);
        assert_eq!(app.form.endpoint, "127.0.0.1:8000/v1");
        assert_eq!(app.form.found.as_ref().unwrap().kind, ServerKind::Vllm);
    }

    #[test]
    fn nothing_found_leaves_the_form_empty() {
        let (mut app, _) = App::new(None, Vec::new());
        app.key(Key::Enter);
        app.key(Key::Char('x'));
        app.scanned(Vec::new());
        assert_eq!(app.form.scan, Scan::Done(Vec::new()));
        assert_eq!(app.form.endpoint, "x");
        assert_eq!(app.field, Field::Endpoint);
    }

    #[test]
    fn m_lists_saved_models_and_switches_to_one() {
        let other = Profile {
            name: "old".into(),
            model: "older-model".into(),
            ..profile()
        };
        let (mut app, _) = App::new(Some(profile()), Vec::new());
        assert_eq!(app.key(Key::Char('m')), Action::None);
        assert_eq!(app.view, View::Connected, "nothing saved, nothing listed");
        app.profiles = vec![profile(), other.clone()];
        app.key(Key::Char('m'));
        assert_eq!(app.view, View::Models);
        assert_eq!(app.model_pick, 0, "starts on the one in use");
        app.key(Key::Down);
        assert_eq!(app.key(Key::Enter), Action::UseProfile(other.clone()));
        assert_eq!(
            app.using(other.clone(), "now".into()),
            Action::Check(other.clone())
        );
        assert_eq!(app.view, View::Connected);
        assert_eq!(app.profile, Some(other));
    }
}
