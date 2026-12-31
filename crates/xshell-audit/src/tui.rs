//! A full-screen browser for an audit directory: the session list, a
//! session's flow of events with a preview of the selected record, one record
//! in full, and the state of every log.
//!
//! `App` holds the state and turns keys into changes and a frame of lines; it
//! never touches the terminal, so it is tested without one. `run` owns the
//! terminal. Everything shown comes from `AuditView` and `render`, so the
//! browser shows only verified records, with recorded text made safe to print.
//!
//! The directory is read again, and verified again, whenever a log's size or
//! modification time changes.

use crate::explore::{
    AuditDirectory, AuditView, FlowFilter, Health, IndexRead, IndexStatus, LogView, SessionKey,
    SessionSummary, short,
};
use crate::render::{self, FlowColumns, Style};
use crate::verify::TrustedKey;
use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant, SystemTime};

/// A key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Tab,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    CtrlC,
}

/// The keys in bytes read from a terminal in raw mode.
pub fn parse_keys(bytes: &[u8]) -> Vec<Key> {
    let text = String::from_utf8_lossy(bytes);
    let mut characters = text.chars().peekable();
    let mut keys = Vec::new();
    while let Some(character) = characters.next() {
        keys.push(match character {
            '\r' | '\n' => Key::Enter,
            '\t' => Key::Tab,
            '\u{7f}' | '\u{8}' => Key::Backspace,
            '\u{3}' => Key::CtrlC,
            '\u{1b}' => match characters.peek() {
                Some('[') | Some('O') => {
                    characters.next();
                    let mut sequence = String::new();
                    for next in characters.by_ref() {
                        sequence.push(next);
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                    match sequence.as_str() {
                        "A" => Key::Up,
                        "B" => Key::Down,
                        "C" => Key::Right,
                        "D" => Key::Left,
                        "H" | "1~" | "7~" => Key::Home,
                        "F" | "4~" | "8~" => Key::End,
                        "5~" => Key::PageUp,
                        "6~" => Key::PageDown,
                        _ => continue,
                    }
                }
                _ => Key::Esc,
            },
            character if character.is_control() => continue,
            character => Key::Char(character),
        });
    }
    keys
}

/// How a line of a frame, or a part of one, is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attr {
    Normal,
    Dim,
    Bold,
    Title,
    Bad,
    Warn,
    Good,
    Cyan,
    Blue,
    Magenta,
    Selected,
    /// The selected line, when it records a problem.
    SelectedBad,
}

impl Attr {
    /// The SGR parameters. Without color, only weight and reverse video
    /// remain, so a problem is bold and the selection is still a bar.
    fn sgr(self, color: bool) -> &'static str {
        match (self, color) {
            // xshell's palette, in 256 colours so every terminal shows it:
            // text in the terminal's own colour, red (160) for problems and
            // titles, gold (214) for what needs a look, greys for the rest,
            // and a dark bar for the selection.
            (Self::Normal, _) => "0",
            (Self::Dim, true) => "38;5;244",
            (Self::Dim, false) => "2",
            (Self::Bold, _) => "1",
            (Self::Title, true) => "1;38;5;160",
            (Self::Title, false) => "1",
            (Self::Selected, true) => "1;48;5;236",
            (Self::Selected, false) => "7",
            (Self::Bad, true) => "1;38;5;160",
            (Self::Bad, false) => "1",
            (Self::SelectedBad, true) => "1;38;5;197;48;5;236",
            (Self::SelectedBad, false) => "1;7",
            (Self::Warn, true) => "38;5;214",
            (Self::Good, true) => "38;5;250",
            (Self::Cyan, true) => "38;5;214",
            (Self::Blue, true) => "38;5;208",
            (Self::Magenta, true) => "38;5;98",
            (Self::Warn | Self::Good | Self::Cyan | Self::Blue | Self::Magenta, false) => "0",
        }
    }
}

/// One line of a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    /// How the line is drawn where no span says otherwise.
    pub attr: Attr,
    /// Parts drawn differently: character ranges of `text`, start to end.
    /// A selected line is drawn as one bar and ignores them.
    pub spans: Vec<(usize, usize, Attr)>,
}

impl Line {
    /// How the character at `position` is drawn.
    pub fn attr_at(&self, position: usize) -> Attr {
        if matches!(self.attr, Attr::Selected | Attr::SelectedBad) {
            return self.attr;
        }
        self.spans
            .iter()
            .rev()
            .find(|(start, end, _)| (*start..*end).contains(&position))
            .map_or(self.attr, |(_, _, attr)| *attr)
    }

    /// The text some attribute covers, for tests and nothing else.
    #[cfg(test)]
    fn drawn(&self, wanted: Attr) -> String {
        self.text
            .chars()
            .enumerate()
            .filter(|(position, _)| self.attr_at(*position) == wanted)
            .map(|(_, character)| character)
            .collect()
    }

    fn selected(mut self, selected: bool, problem: bool) -> Self {
        if selected {
            self.attr = if problem {
                Attr::SelectedBad
            } else {
                Attr::Selected
            };
        }
        self
    }

    /// Append text drawn as `attr`.
    fn push(&mut self, text: &str, attr: Attr) {
        let start = self.text.chars().count();
        self.text.push_str(text);
        if attr != self.attr {
            self.spans.push((start, start + text.chars().count(), attr));
        }
    }
}

fn line(text: impl Into<String>, attr: Attr) -> Line {
    Line {
        text: text.into(),
        attr,
        spans: Vec::new(),
    }
}

/// The color of an event type in a flow: who acted.
fn kind_attr(label: &str) -> Attr {
    match label {
        "input" => Attr::Bold,
        "agent_response" | "auto_continued" => Attr::Blue,
        "tool_requested" | "tool_decision" | "tool_result" => Attr::Cyan,
        "turn_started" | "turn_finished" | "turn_context" | "subagent_started"
        | "subagent_finished" => Attr::Magenta,
        "agent_error" => Attr::Bad,
        "shell_finished" | "terminal_stream" | "cwd_changed" => Attr::Good,
        _ => Attr::Dim,
    }
}

/// A color for a session's name, the same wherever the name appears.
fn session_attr(name: &str) -> Attr {
    const COLORS: [Attr; 4] = [Attr::Cyan, Attr::Magenta, Attr::Blue, Attr::Good];
    let sum: usize = name.bytes().map(usize::from).sum();
    COLORS[sum % COLORS.len()]
}

fn health_attr(health: Health) -> Attr {
    match health {
        Health::Verified => Attr::Good,
        Health::Open => Attr::Warn,
        Health::Failed => Attr::Bad,
    }
}

/// A line of a record's detail: the field name dim, and the values that say
/// whether to trust the record colored.
fn detail_line(text: &str) -> Line {
    let mut out = line(" ", Attr::Normal);
    let name: String = text.chars().take(10).collect();
    let value: String = text.chars().skip(11).collect();
    if text.starts_with(' ') || text.chars().count() < 11 || text.chars().nth(10) != Some(' ') {
        // A heading, or a line of a value's block.
        let heading = !text.starts_with(' ') && !text.is_empty();
        out.push(text, if heading { Attr::Dim } else { Attr::Normal });
        return out;
    }
    out.push(&name, Attr::Dim);
    out.push(" ", Attr::Normal);
    let attr = match name.trim_end() {
        "signed" if value.starts_with("by ") => Attr::Good,
        "signed" => Attr::Warn,
        "log state" if value.starts_with("FAILED") => Attr::Bad,
        "log state" if value.contains("closed by a final checkpoint") => Attr::Good,
        "log state" => Attr::Warn,
        "index" => Attr::Bad,
        "type" => match kind_attr(render::kind_label(&value)) {
            Attr::Dim => Attr::Bold,
            attr => attr,
        },
        "record" | "session" => Attr::Bold,
        _ => Attr::Normal,
    };
    out.push(&value, attr);
    out
}

/// Key hints: each key bold, what it does dim.
fn hint_line(hints: &str) -> Line {
    let mut out = line(" ", Attr::Dim);
    for hint in hints.split("  ").filter(|hint| !hint.is_empty()) {
        let (key, action) = hint.split_once(' ').unwrap_or((hint, ""));
        out.push(key, Attr::Bold);
        out.push(&format!(" {action}  "), Attr::Dim);
    }
    out
}

/// `text` in at most `columns` characters.
fn fit(text: &str, columns: usize) -> String {
    if text.chars().count() <= columns {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(columns.saturating_sub(1)).collect();
    if columns > 0 {
        out.push('…');
    }
    out
}

/// `text` broken into lines of at most `columns` characters.
fn wrap(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let characters: Vec<char> = text.chars().collect();
    if characters.is_empty() {
        return vec![String::new()];
    }
    characters
        .chunks(columns)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

/// Keep `cursor` inside a window of `height` lines starting at `top`.
fn scroll_to(cursor: usize, top: &mut usize, height: usize) {
    if cursor < *top {
        *top = cursor;
    } else if height > 0 && cursor >= *top + height {
        *top = cursor + 1 - height;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Sessions,
    Flow,
    Detail,
    Logs,
}

/// One record of the flow, as the list shows it.
#[derive(Debug, Clone)]
struct Row {
    reference: String,
    line: Line,
    problem: bool,
    turn: Option<String>,
    timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptKind {
    Grep,
    Types,
}

#[derive(Debug, Clone)]
struct Prompt {
    kind: PromptKind,
    text: String,
}

/// What the terminal loop should do after a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Continue,
    Quit,
}

/// The browser's state.
pub struct App {
    directory: AuditDirectory,
    key: TrustedKey,
    /// The key came from beside the logs, not from the operator.
    adjacent_key: bool,
    utc: bool,
    color: bool,
    view: AuditView,
    stamp: Vec<(u64, Option<SystemTime>)>,
    screen: Screen,

    sessions: Vec<SessionSummary>,
    show_incidental: bool,
    session_cursor: usize,
    session_top: usize,

    /// The session whose flow is open; `None` is every session.
    flow_key: Option<SessionKey>,
    flow_title: String,
    filter: FlowFilter,
    rows: Vec<Row>,
    flow_cursor: usize,
    flow_top: usize,
    /// Keep the selection on the newest record as records arrive.
    follow: bool,
    preview: bool,

    detail_reference: String,
    detail_scroll: usize,
    /// Where `Detail` returns to.
    detail_from: Screen,

    log_cursor: usize,
    log_top: usize,

    prompt: Option<Prompt>,
    status: String,
}

impl App {
    pub fn new(
        directory: AuditDirectory,
        key: TrustedKey,
        adjacent_key: bool,
        utc: bool,
        color: bool,
    ) -> Result<Self> {
        let view = AuditView::load(&directory, &key)?;
        let mut app = Self {
            stamp: stamp(&directory),
            directory,
            key,
            adjacent_key,
            utc,
            color,
            view,
            screen: Screen::Sessions,
            sessions: Vec::new(),
            show_incidental: false,
            session_cursor: 0,
            session_top: 0,
            flow_key: None,
            flow_title: String::new(),
            filter: FlowFilter::default(),
            rows: Vec::new(),
            flow_cursor: 0,
            flow_top: 0,
            follow: false,
            preview: true,
            detail_reference: String::new(),
            detail_scroll: 0,
            detail_from: Screen::Flow,
            log_cursor: 0,
            log_top: 0,
            prompt: None,
            status: String::new(),
        };
        app.list_sessions();
        app.session_cursor = app.sessions.len().saturating_sub(1);
        Ok(app)
    }

    fn style(&self) -> Style {
        Style {
            color: false,
            utc: self.utc,
            width: None,
        }
    }

    fn list_sessions(&mut self) {
        let selected = self
            .sessions
            .get(self.session_cursor)
            .map(|session| session.key.clone());
        self.sessions = self
            .view
            .sessions()
            .into_iter()
            .filter(|session| self.show_incidental || !session.incidental)
            .collect();
        self.session_cursor = selected
            .and_then(|key| self.sessions.iter().position(|session| session.key == key))
            .unwrap_or(self.session_cursor)
            .min(self.sessions.len().saturating_sub(1));
    }

    /// Open the flow of the session a selector names.
    pub fn open_selector(&mut self, selector: &str) -> Result<()> {
        let key = self.view.select(selector)?;
        self.open_flow(Some(key));
        Ok(())
    }

    fn open_flow(&mut self, key: Option<SessionKey>) {
        self.flow_title = match &key {
            None => "every session".to_owned(),
            Some(SessionKey::Audit(id)) => format!("audit session {id}"),
            Some(SessionKey::Xshell(id)) => {
                let name = self
                    .view
                    .sessions()
                    .into_iter()
                    .find(|session| session.key == SessionKey::Xshell(id.clone()))
                    .map(|session| session.name)
                    .unwrap_or_default();
                format!("{} ({id})", render::one_line(&name, 40))
            }
        };
        self.flow_key = key;
        self.filter = FlowFilter::default();
        self.build_rows(None);
        self.flow_cursor = self.rows.len().saturating_sub(1);
        self.flow_top = 0;
        self.screen = Screen::Flow;
    }

    /// Rebuild the flow's rows, keeping the selection on `keep` if it is
    /// still listed.
    fn build_rows(&mut self, keep: Option<String>) {
        let style = self.style();
        let columns = FlowColumns {
            session: self.flow_key.is_none(),
            unsigned: true,
        };
        self.rows = self
            .view
            .flow(self.flow_key.as_ref(), &self.filter)
            .iter()
            .map(|event| Row {
                reference: event.reference(),
                line: flow_row(&render::flow_parts(
                    &event.log.audit_session,
                    event.entry,
                    event.signed,
                    columns,
                    style.utc,
                )),
                problem: crate::explore::is_problem(event.entry.event()),
                turn: event.entry.context.turn.clone(),
                timestamp_ms: event.entry.timestamp_ms(),
            })
            .collect();
        let last = self.rows.len().saturating_sub(1);
        self.flow_cursor = if self.follow {
            last
        } else {
            keep.and_then(|reference| self.rows.iter().position(|row| row.reference == reference))
                .unwrap_or(self.flow_cursor)
                .min(last)
        };
    }

    fn selected_reference(&self) -> Option<String> {
        self.rows
            .get(self.flow_cursor)
            .map(|row| row.reference.clone())
    }

    fn refilter(&mut self) {
        let keep = self.selected_reference();
        self.build_rows(keep);
    }

    /// Read the directory again. Selections stay on what they named.
    pub fn reload(&mut self) -> Result<()> {
        self.view = AuditView::load(&self.directory, &self.key)?;
        self.stamp = stamp(&self.directory);
        self.list_sessions();
        if matches!(self.screen, Screen::Flow | Screen::Detail) {
            self.refilter();
        }
        self.log_cursor = self.log_cursor.min(self.view.logs.len().saturating_sub(1));
        Ok(())
    }

    /// Read the directory again if a log changed. Returns whether it did.
    pub fn refresh_if_changed(&mut self) -> Result<bool> {
        if stamp(&self.directory) == self.stamp {
            return Ok(false);
        }
        self.reload()?;
        Ok(true)
    }

    fn detail_lines(&self, reference: &str) -> Vec<String> {
        match self.view.resolve(reference) {
            Ok(event) => render::event_detail(&event, &self.view.related(&event), &self.style())
                .lines()
                .map(str::to_owned)
                .collect(),
            Err(error) => vec![format!("{error:#}")],
        }
    }

    pub fn handle(&mut self, key: Key) -> Outcome {
        if key == Key::CtrlC {
            return Outcome::Quit;
        }
        self.status.clear();
        if self.prompt.is_some() {
            self.handle_prompt(key);
            return Outcome::Continue;
        }
        if key == Key::Char('r') {
            if let Err(error) = self.reload() {
                self.status = format!("cannot read the directory: {error:#}");
            } else {
                self.status = "read again".into();
            }
            return Outcome::Continue;
        }
        match self.screen {
            Screen::Sessions => self.handle_sessions(key),
            Screen::Flow => self.handle_flow(key),
            Screen::Detail => self.handle_detail(key),
            Screen::Logs => self.handle_logs(key),
        }
    }

    fn handle_prompt(&mut self, key: Key) {
        let Some(prompt) = &mut self.prompt else {
            return;
        };
        match key {
            Key::Char(character) => prompt.text.push(character),
            Key::Backspace => {
                prompt.text.pop();
            }
            Key::Esc => self.prompt = None,
            Key::Enter => {
                let prompt = self.prompt.take().expect("checked");
                let text = prompt.text.trim();
                match prompt.kind {
                    PromptKind::Grep => {
                        self.filter.grep = (!text.is_empty()).then(|| text.to_owned());
                    }
                    PromptKind::Types => {
                        self.filter.types = text
                            .split(',')
                            .map(str::trim)
                            .filter(|kind| !kind.is_empty())
                            .map(|kind| render::kind_from_label(kind).to_owned())
                            .collect();
                    }
                }
                self.refilter();
            }
            _ => {}
        }
    }

    fn handle_sessions(&mut self, key: Key) -> Outcome {
        let last = self.sessions.len().saturating_sub(1);
        match key {
            Key::Char('q') | Key::Esc => return Outcome::Quit,
            Key::Enter | Key::Right | Key::Char('l') => {
                if let Some(session) = self.sessions.get(self.session_cursor) {
                    self.open_flow(Some(session.key.clone()));
                }
            }
            Key::Char('*') => self.open_flow(None),
            Key::Char('a') => {
                self.show_incidental = !self.show_incidental;
                self.list_sessions();
            }
            Key::Char('c') => self.screen = Screen::Logs,
            other => move_cursor(&mut self.session_cursor, last, other),
        }
        Outcome::Continue
    }

    fn handle_flow(&mut self, key: Key) -> Outcome {
        let last = self.rows.len().saturating_sub(1);
        match key {
            Key::Char('q') | Key::Esc | Key::Left | Key::Char('h') => {
                self.screen = Screen::Sessions;
            }
            Key::Enter | Key::Right | Key::Char('l') => {
                if let Some(reference) = self.selected_reference() {
                    self.detail_reference = reference;
                    self.detail_scroll = 0;
                    self.detail_from = Screen::Flow;
                    self.screen = Screen::Detail;
                }
            }
            Key::Char('p') => {
                self.filter.problems = !self.filter.problems;
                self.refilter();
            }
            Key::Char('T') => {
                self.filter.turn = match self.filter.turn {
                    Some(_) => None,
                    None => self
                        .rows
                        .get(self.flow_cursor)
                        .and_then(|row| row.turn.clone()),
                };
                if self.filter.turn.is_none() {
                    self.status = "no turn filter".into();
                }
                self.refilter();
            }
            Key::Char('/') => {
                self.prompt = Some(Prompt {
                    kind: PromptKind::Grep,
                    text: self.filter.grep.clone().unwrap_or_default(),
                });
            }
            Key::Char('t') => {
                self.prompt = Some(Prompt {
                    kind: PromptKind::Types,
                    text: self
                        .filter
                        .types
                        .iter()
                        .map(|kind| render::kind_label(kind))
                        .collect::<Vec<_>>()
                        .join(","),
                });
            }
            Key::Char('x') => {
                self.filter = FlowFilter::default();
                self.refilter();
            }
            Key::Char('f') => {
                self.follow = !self.follow;
                if self.follow {
                    self.flow_cursor = last;
                }
            }
            Key::Char('d') | Key::Tab => self.preview = !self.preview,
            other => {
                let before = self.flow_cursor;
                move_cursor(&mut self.flow_cursor, last, other);
                if self.flow_cursor != before && self.flow_cursor != last {
                    self.follow = false;
                }
            }
        }
        Outcome::Continue
    }

    fn handle_detail(&mut self, key: Key) -> Outcome {
        match key {
            Key::Char('q') | Key::Esc | Key::Left | Key::Char('h') => {
                self.screen = self.detail_from;
            }
            Key::Char(']') | Key::Char('n') | Key::Char('[') | Key::Char('N') => {
                let forward = matches!(key, Key::Char(']') | Key::Char('n'));
                let last = self.rows.len().saturating_sub(1);
                self.flow_cursor = if forward {
                    (self.flow_cursor + 1).min(last)
                } else {
                    self.flow_cursor.saturating_sub(1)
                };
                if let Some(reference) = self.selected_reference() {
                    self.detail_reference = reference;
                    self.detail_scroll = 0;
                }
            }
            // The frame clamps the scroll to the text's length.
            other => move_cursor(&mut self.detail_scroll, usize::MAX - 1, other),
        }
        Outcome::Continue
    }

    fn handle_logs(&mut self, key: Key) -> Outcome {
        let last = self.view.logs.len().saturating_sub(1);
        match key {
            Key::Char('q') | Key::Esc | Key::Left | Key::Char('h') | Key::Char('c') => {
                self.screen = Screen::Sessions;
            }
            Key::Enter | Key::Right | Key::Char('l') => {
                if let Some(log) = self.view.logs.get(self.log_cursor) {
                    self.open_flow(Some(SessionKey::Audit(log.audit_session.clone())));
                }
            }
            other => move_cursor(&mut self.log_cursor, last, other),
        }
        Outcome::Continue
    }

    fn title(&self) -> Line {
        let health = self.view.health();
        let count = |wanted: Health| {
            self.view
                .logs
                .iter()
                .filter(|log| log.health() == wanted)
                .count()
        };
        let failed = health == Health::Failed;
        let base = if failed { Attr::Bad } else { Attr::Title };
        let mut title = line("", base);
        title.push(" xshell-audit", base);
        title.push(
            &format!(
                "  {}  {} logs: ",
                self.directory.root().display(),
                self.view.logs.len()
            ),
            if failed { base } else { Attr::Normal },
        );
        for (position, wanted) in [Health::Verified, Health::Open, Health::Failed]
            .into_iter()
            .enumerate()
        {
            let found = count(wanted);
            if position > 0 {
                title.push(", ", if failed { base } else { Attr::Normal });
            }
            title.push(
                &format!("{found} {}", wanted.label().to_lowercase()),
                if found > 0 || wanted == Health::Verified {
                    health_attr(wanted)
                } else {
                    Attr::Dim
                },
            );
        }
        if !self.view.missing_logs.is_empty() {
            title.push(
                &format!(", {} MISSING", self.view.missing_logs.len()),
                Attr::Bad,
            );
        }
        if let IndexRead::Unusable(_) = self.view.index {
            title.push(", index UNUSABLE", Attr::Bad);
        }
        if self.adjacent_key {
            title.push("  [key from beside the logs]", Attr::Warn);
        }
        title
    }

    /// Whether frames are drawn in color.
    pub fn color(&self) -> bool {
        self.color
    }

    fn filter_text(&self) -> String {
        let mut parts = Vec::new();
        if self.filter.problems {
            parts.push("problems".to_owned());
        }
        if !self.filter.types.is_empty() {
            parts.push(format!("type {}", self.filter.types.join(",")));
        }
        if let Some(turn) = &self.filter.turn {
            parts.push(format!("turn {}", short(turn)));
        }
        if let Some(text) = &self.filter.grep {
            parts.push(format!("/{}/", render::one_line(text, 30)));
        }
        if self.follow {
            parts.push("following".to_owned());
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("  [{}]", parts.join(", "))
        }
    }

    /// The screen as exactly `rows` lines of at most `columns` characters.
    pub fn frame(&mut self, columns: usize, rows: usize) -> Vec<Line> {
        let mut lines = vec![self.title()];
        let body = rows.saturating_sub(3);
        let hints = match self.screen {
            Screen::Sessions => {
                let table = render::sessions_table(&self.sessions, &self.style());
                let mut table = table.lines();
                lines.push(line(
                    format!(" {}", table.next().unwrap_or_default()),
                    Attr::Dim,
                ));
                scroll_to(self.session_cursor, &mut self.session_top, body);
                for (position, text) in table.enumerate().skip(self.session_top).take(body) {
                    let session = &self.sessions[position];
                    let failed = session.health == Health::Failed;
                    lines.push(
                        session_row(text, session)
                            .selected(position == self.session_cursor, failed),
                    );
                }
                "enter open  * every session  a logs without a session  c log states  \
                         r read again  q quit"
            }
            Screen::Flow => {
                // Lines carry the time of day; the day is the selection's.
                let day = self
                    .rows
                    .get(self.flow_cursor)
                    .map_or(String::new(), |row| {
                        let (date, _) = render::date_and_time(row.timestamp_ms, self.utc);
                        format!("  {date}{}", if self.utc { " UTC" } else { "" })
                    });
                lines.push(line(
                    format!(
                        " {}  {} record(s){}{day}",
                        self.flow_title,
                        self.rows.len(),
                        self.filter_text()
                    ),
                    Attr::Dim,
                ));
                let preview = if self.preview && body >= 8 {
                    body * 2 / 5
                } else {
                    0
                };
                let list = body - preview;
                scroll_to(self.flow_cursor, &mut self.flow_top, list);
                let shown: Vec<Line> = self
                    .rows
                    .iter()
                    .enumerate()
                    .skip(self.flow_top)
                    .take(list)
                    .map(|(position, row)| {
                        row.line
                            .clone()
                            .selected(position == self.flow_cursor, row.problem)
                    })
                    .collect();
                let mut shown = shown;
                if shown.is_empty() {
                    shown.push(line(" no records match", Attr::Dim));
                }
                let filled = shown.len();
                lines.extend(shown);
                lines.extend((filled..list).map(|_| line("", Attr::Normal)));
                if preview > 0 {
                    lines.push(line("─".repeat(columns), Attr::Dim));
                    // The event first: where the record sits is on its
                    // line above, and in full on the record's own screen.
                    let detail = self
                        .selected_reference()
                        .map(|reference| self.detail_lines(&reference))
                        .unwrap_or_default();
                    let split = detail
                        .iter()
                        .position(String::is_empty)
                        .map_or(0, |blank| blank + 1);
                    let signed = detail
                        .iter()
                        .take(split)
                        .filter(|text| text.starts_with("signed") || text.starts_with("log state"))
                        .cloned();
                    let detail: Vec<String> =
                        signed.chain(detail.iter().skip(split).cloned()).collect();
                    lines.extend(
                        detail
                            .into_iter()
                            .take(preview - 1)
                            .map(|text| detail_line(&text)),
                    );
                }
                "enter record  p problems  t types  T turn  / text  x clear  f follow  \
                         d preview  esc back"
            }
            Screen::Detail => {
                // Only a line's first part is a field name and its value;
                // what wraps below it is more of the value.
                let wrapped: Vec<Line> = self
                    .detail_lines(&self.detail_reference)
                    .iter()
                    .flat_map(|text| {
                        let colored = detail_line(text);
                        wrap(text, columns.saturating_sub(2))
                            .into_iter()
                            .enumerate()
                            .map(move |(part, text)| {
                                let mut line = line(format!(" {text}"), Attr::Normal);
                                if part == 0 {
                                    line.spans.clone_from(&colored.spans);
                                }
                                line
                            })
                    })
                    .collect();
                self.detail_scroll = self.detail_scroll.min(wrapped.len().saturating_sub(body));
                lines.push(line(
                    format!(
                        " record {}  line {} of {}",
                        self.detail_reference,
                        self.detail_scroll + 1,
                        wrapped.len()
                    ),
                    Attr::Dim,
                ));
                lines.extend(wrapped.into_iter().skip(self.detail_scroll).take(body));
                "up/down scroll  n next record  N previous  esc back"
            }
            Screen::Logs => {
                lines.push(line(
                    format!(
                        " {:<8} {:<36} {:>7} {:>7}  {:<7}  STATE",
                        "", "AUDIT SESSION", "RECORDS", "SIGNED", "WRITER"
                    ),
                    Attr::Dim,
                ));
                let missing = self.view.missing_logs.len().min(body / 2);
                for session in self.view.missing_logs.iter().take(missing) {
                    lines.push(line(
                        format!(" MISSING  {session}  the index holds it but it has no log"),
                        Attr::Bad,
                    ));
                }
                let list = body - missing;
                scroll_to(self.log_cursor, &mut self.log_top, list);
                for (position, log) in self
                    .view
                    .logs
                    .iter()
                    .enumerate()
                    .skip(self.log_top)
                    .take(list)
                {
                    let health = log.health();
                    let mut row = line(
                        log_line(log),
                        if health == Health::Failed {
                            Attr::Bad
                        } else {
                            Attr::Normal
                        },
                    );
                    row.spans.push((1, 9, health_attr(health)));
                    row.spans.push((10, 46, Attr::Dim));
                    lines.push(row.selected(position == self.log_cursor, health == Health::Failed));
                }
                "enter this log's records  r read again  esc back"
            }
        };
        lines.truncate(rows.saturating_sub(1));
        while lines.len() + 1 < rows {
            lines.push(line("", Attr::Normal));
        }
        lines.push(match &self.prompt {
            Some(prompt) => line(
                format!(
                    " {}: {}_",
                    match prompt.kind {
                        PromptKind::Grep => "text to find (empty clears)",
                        PromptKind::Types => "event types, comma separated (empty clears)",
                    },
                    prompt.text
                ),
                Attr::Title,
            ),
            None if !self.status.is_empty() => line(format!(" {}", self.status), Attr::Warn),
            None => hint_line(hints),
        });
        for line in &mut lines {
            line.text = fit(&line.text, columns);
        }
        lines.truncate(rows);
        lines
    }
}

/// A flow record as a line: the time and reference dim, the session and the
/// event type in their colors, a problem red.
fn flow_row(parts: &render::FlowParts) -> Line {
    let mut row = line(" ", Attr::Normal);
    row.push(
        &format!("{} {:<13} ", parts.time, parts.reference),
        Attr::Dim,
    );
    row.push(if parts.problem { "!" } else { " " }, Attr::Bad);
    row.push(if parts.unsigned { "~ " } else { "  " }, Attr::Warn);
    if let Some(name) = &parts.session {
        row.push(&format!("{name:<14} "), session_attr(name));
    }
    row.push(&"  ".repeat(parts.depth), Attr::Normal);
    row.push(
        &format!("{:<17} ", parts.label),
        if parts.problem {
            Attr::Bad
        } else {
            kind_attr(parts.label)
        },
    );
    row.push(
        &parts.summary,
        if parts.problem {
            Attr::Bad
        } else {
            Attr::Normal
        },
    );
    row
}

/// A row of the session table: the ID dim, the name bold, counts of trouble
/// red, and the integrity state in its color.
fn session_row(text: &str, session: &SessionSummary) -> Line {
    let mut row = line(format!(" {text}"), Attr::Normal);
    row.spans.push((1, 10, Attr::Dim));
    row.spans.push((11, 29, Attr::Bold));
    if session.unfinished_turns > 0 {
        row.spans.push((89, 95, Attr::Bad));
    }
    if session.errors > 0 {
        row.spans.push((96, 102, Attr::Bad));
    }
    let label = session.health.label();
    let end = row.text.chars().count();
    if row.text.ends_with(label) {
        row.spans.push((
            end - label.chars().count(),
            end,
            health_attr(session.health),
        ));
    }
    row
}

fn log_line(log: &LogView) -> String {
    let state = match &log.index {
        IndexStatus::Disagrees(_) => format!("index {}", render::index_text(&log.index)),
        _ => render::integrity_text(&log.integrity),
    };
    format!(
        " {:<8} {:<36} {:>7} {:>7}  {:<7}  {state}",
        log.health().label(),
        log.audit_session,
        log.records.len(),
        log.signed_records(),
        log.origin().label()
    )
}

/// Move a list's selection for a navigation key.
fn move_cursor(cursor: &mut usize, last: usize, key: Key) {
    const PAGE: usize = 15;
    *cursor = match key {
        Key::Up | Key::Char('k') => cursor.saturating_sub(1),
        Key::Down | Key::Char('j') => cursor.saturating_add(1),
        Key::PageUp | Key::Char('b') => cursor.saturating_sub(PAGE),
        Key::PageDown | Key::Char(' ') => cursor.saturating_add(PAGE),
        Key::Home | Key::Char('g') => 0,
        Key::End | Key::Char('G') => last,
        _ => *cursor,
    }
    .min(last);
}

/// Each log's size and modification time: what changes when one is written.
fn stamp(directory: &AuditDirectory) -> Vec<(u64, Option<SystemTime>)> {
    directory
        .log_paths()
        .unwrap_or_default()
        .iter()
        .map(|path| {
            std::fs::metadata(path)
                .map(|metadata| (metadata.len(), metadata.modified().ok()))
                .unwrap_or((0, None))
        })
        .collect()
}

/// The terminal in raw mode on its alternate screen, restored when dropped.
struct Terminal {
    saved: nix::sys::termios::Termios,
}

impl Terminal {
    fn enter() -> Result<Self> {
        use nix::sys::termios::{SetArg, cfmakeraw, tcgetattr, tcsetattr};
        let stdin = std::io::stdin();
        let saved = tcgetattr(&stdin).context("cannot read the terminal's settings")?;
        let mut raw = saved.clone();
        cfmakeraw(&mut raw);
        tcsetattr(&stdin, SetArg::TCSAFLUSH, &raw).context("cannot set the terminal raw")?;
        let terminal = Self { saved };
        let mut out = std::io::stdout().lock();
        out.write_all(b"\x1b[?1049h\x1b[?25l")?;
        out.flush()?;
        Ok(terminal)
    }

    fn size() -> (usize, usize) {
        // SAFETY: `winsize` is plain data, for which all-zero bytes are valid.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer, which
        // refers to a live value owned by this frame.
        let result = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
        if result == 0 && size.ws_col > 0 && size.ws_row > 0 {
            (size.ws_col as usize, size.ws_row as usize)
        } else {
            (80, 24)
        }
    }

    /// Bytes typed within `wait`, or none.
    fn read(wait: Duration) -> Result<Vec<u8>> {
        let mut poll = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` points to one live `pollfd`, and the count is 1.
        let ready = unsafe { libc::poll(&mut poll, 1, wait.as_millis() as libc::c_int) };
        if ready <= 0 || poll.revents & libc::POLLIN == 0 {
            if poll.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                bail!("the terminal went away");
            }
            return Ok(Vec::new());
        }
        let mut buffer = [0_u8; 256];
        // SAFETY: the pointer and length describe `buffer`, which is live and
        // writable for the whole call.
        let count =
            unsafe { libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count <= 0 {
            bail!("the terminal went away");
        }
        Ok(buffer[..count as usize].to_vec())
    }

    fn draw(frame: &[Line], columns: usize, color: bool) -> Result<()> {
        let mut screen = String::from("\x1b[H");
        for (row, line) in frame.iter().enumerate() {
            screen.push_str(&format!("\x1b[{};1H", row + 1));
            let mut current = None;
            for (position, character) in line.text.chars().enumerate() {
                let attr = line.attr_at(position);
                if current != Some(attr) {
                    screen.push_str(&format!("\x1b[0;{}m", attr.sgr(color)));
                    current = Some(attr);
                }
                screen.push(character);
            }
            // A selected line is drawn to the edge, so its bar is whole.
            if matches!(line.attr, Attr::Selected | Attr::SelectedBad) {
                let drawn = line.text.chars().count();
                screen.push_str(&format!("\x1b[0;{}m", line.attr.sgr(color)));
                screen.push_str(&" ".repeat(columns.saturating_sub(drawn)));
            }
            screen.push_str("\x1b[0m\x1b[K");
        }
        let mut out = std::io::stdout().lock();
        out.write_all(screen.as_bytes())?;
        out.flush()?;
        Ok(())
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
        let _ = nix::sys::termios::tcsetattr(
            std::io::stdin(),
            nix::sys::termios::SetArg::TCSAFLUSH,
            &self.saved,
        );
    }
}

/// Run the browser on the terminal until the operator quits.
pub fn run(mut app: App) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("the browser needs a terminal; use `show`, `sessions` or `tail` in a pipe");
    }
    let _terminal = Terminal::enter()?;
    let mut drawn: Option<(usize, usize)> = None;
    let mut checked = Instant::now();
    loop {
        let size = Terminal::size();
        if drawn != Some(size) {
            Terminal::draw(&app.frame(size.0, size.1), size.0, app.color())?;
            drawn = Some(size);
        }
        for key in parse_keys(&Terminal::read(Duration::from_millis(250))?) {
            if app.handle(key) == Outcome::Quit {
                return Ok(());
            }
            drawn = None;
        }
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            match app.refresh_if_changed() {
                Ok(true) => drawn = None,
                Ok(false) => {}
                Err(error) => {
                    app.status = format!("cannot read the directory: {error:#}");
                    drawn = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{AuditLogWriter, SigningIdentity};
    use crate::model::AuditEvent;
    use tempfile::TempDir;

    const SESSION: &str = "5e55104a-0000-4000-8000-000000000001";

    struct Fixture {
        temp: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            SigningIdentity::load_or_create(temp.path()).unwrap();
            Self { temp }
        }

        fn writer(&self) -> AuditLogWriter {
            let identity = SigningIdentity::load_or_create(self.temp.path()).unwrap();
            AuditLogWriter::create(self.temp.path(), identity, 501, 4).unwrap()
        }

        fn app(&self) -> App {
            let directory = AuditDirectory::new(self.temp.path());
            let key = TrustedKey::load(&directory.public_key()).unwrap();
            App::new(directory, key, true, true, true).unwrap()
        }
    }

    fn input(text: &str) -> AuditEvent {
        AuditEvent::Input {
            route: "agent".into(),
            text: text.into(),
            images: Vec::new(),
        }
    }

    fn session_events() -> Vec<AuditEvent> {
        vec![
            AuditEvent::LogicalSessionAttached {
                action: "xshelld_execution".into(),
                session_id: SESSION.into(),
                name: "bracket".into(),
                host_id: "host".into(),
                host_alias: "bench".into(),
                user: "rich".into(),
                terminal_stream: Some(false),
            },
            input("Model the bracket"),
            AuditEvent::ToolResult {
                call_id: "call-1".into(),
                name: "run_shell".into(),
                result: "clear \x1b[2J the screen".into(),
                outcome: None,
                images: Vec::new(),
            },
            AuditEvent::AgentError {
                message: "the request timed out".into(),
            },
        ]
    }

    fn text(frame: &[Line]) -> String {
        frame
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn keys(app: &mut App, keys: &[Key]) {
        for key in keys {
            assert_eq!(app.handle(*key), Outcome::Continue);
        }
    }

    #[test]
    fn terminal_bytes_become_keys() {
        assert_eq!(
            parse_keys(b"j\x1b[A\x1b[B\x1bOC\x1b[5~\x1b[6~\x1b[H\x1b[4~\r\t\x7f\x03"),
            [
                Key::Char('j'),
                Key::Up,
                Key::Down,
                Key::Right,
                Key::PageUp,
                Key::PageDown,
                Key::Home,
                Key::End,
                Key::Enter,
                Key::Tab,
                Key::Backspace,
                Key::CtrlC,
            ]
        );
        assert_eq!(parse_keys(b"\x1b"), [Key::Esc]);
        assert_eq!(parse_keys("é".as_bytes()), [Key::Char('é')]);
        assert_eq!(
            parse_keys(b"\x1b[200~x"),
            [Key::Char('x')],
            "unknown sequences are dropped"
        );
    }

    #[test]
    fn the_browser_walks_from_sessions_to_a_record_and_back() {
        let fixture = Fixture::new();
        let mut writer = fixture.writer();
        for event in session_events() {
            writer.append(event).unwrap();
        }
        let audit_session = writer.session_id().to_owned();
        writer.close().unwrap();
        let mut app = fixture.app();

        let frame = app.frame(140, 24);
        assert_eq!(frame.len(), 24);
        assert!(
            frame[0]
                .text
                .contains("1 logs: 1 verified, 0 open, 0 failed")
        );
        assert!(frame[0].text.contains("key from beside the logs"));
        assert_eq!(frame[0].attr, Attr::Title);
        assert!(frame[2].text.contains("bracket") && frame[2].attr == Attr::Selected);

        // Into the flow: the newest record is selected, a problem is marked,
        // and the preview shows the selected record.
        keys(&mut app, &[Key::Enter]);
        let frame = app.frame(140, 30);
        let shown = text(&frame);
        assert!(frame[1].text.contains("bracket") && frame[1].text.contains("4 record(s)  20"));
        assert!(frame[5].text.contains("agent_error"));
        assert_eq!(frame[5].attr, Attr::SelectedBad);
        assert!(shown.contains("the request timed out"));
        assert!(shown.contains("signed     by checkpoint 1"), "{shown}");
        assert!(
            !shown.contains('\x1b'),
            "recorded escapes never reach the frame"
        );
        assert!(shown.contains("clear \\e[2J the screen"));

        // One record in full, the previous one, and back out.
        keys(&mut app, &[Key::Up, Key::Enter]);
        let shown = text(&app.frame(140, 30));
        assert!(
            shown.contains(&format!("record     {audit_session}:3")),
            "{shown}"
        );
        assert!(shown.contains("type       tool_result"));
        keys(&mut app, &[Key::Char('N')]);
        assert!(text(&app.frame(140, 30)).contains("Model the bracket"));
        keys(&mut app, &[Key::Esc]);
        assert!(app.frame(140, 30)[1].text.contains("4 record(s)"));
        keys(&mut app, &[Key::Esc]);
        assert!(app.frame(140, 30)[1].text.contains("SESSION"));
        assert_eq!(app.handle(Key::Char('q')), Outcome::Quit);
    }

    #[test]
    fn filters_narrow_the_flow() {
        let fixture = Fixture::new();
        let mut writer = fixture.writer();
        for event in session_events() {
            writer.append(event).unwrap();
        }
        writer.close().unwrap();
        let mut app = fixture.app();
        app.open_selector("bracket").unwrap();

        keys(&mut app, &[Key::Char('p')]);
        assert!(
            app.frame(120, 24)[1]
                .text
                .contains("1 record(s)  [problems]")
        );
        keys(&mut app, &[Key::Char('t')]);
        keys(
            &mut app,
            &"input".chars().map(Key::Char).collect::<Vec<_>>(),
        );
        keys(&mut app, &[Key::Enter]);
        let frame = app.frame(120, 24);
        assert!(
            frame[1].text.contains("0 record(s)") && frame[2].text.contains("no records match")
        );
        keys(&mut app, &[Key::Char('x'), Key::Char('/')]);
        keys(
            &mut app,
            &"BRACKET".chars().map(Key::Char).collect::<Vec<_>>(),
        );
        assert!(app.frame(120, 24)[23].text.contains("text to find"));
        keys(&mut app, &[Key::Backspace, Key::Enter]);
        assert!(
            app.frame(120, 24)[1]
                .text
                .contains("2 record(s)  [/BRACKE/]")
        );
        keys(&mut app, &[Key::Char('t')]);
        keys(
            &mut app,
            &"attached".chars().map(Key::Char).collect::<Vec<_>>(),
        );
        keys(&mut app, &[Key::Enter]);
        let frame = app.frame(120, 24);
        assert!(frame[1].text.contains("1 record(s)"), "{}", frame[1].text);
        assert!(frame[2].text.contains("attached"));
        // A prompt left with Esc changes nothing.
        keys(&mut app, &[Key::Char('/'), Key::Char('z'), Key::Esc]);
        assert!(app.frame(120, 24)[1].text.contains("1 record(s)"));
    }

    #[test]
    fn new_records_appear_and_a_changed_log_turns_the_title_bad() {
        let fixture = Fixture::new();
        let mut writer = fixture.writer();
        for event in session_events() {
            writer.append(event).unwrap();
        }
        let mut app = fixture.app();
        app.open_selector("bracket").unwrap();
        keys(&mut app, &[Key::Char('f')]);
        assert!(!app.refresh_if_changed().unwrap(), "nothing was written");

        writer.append(input("a later request")).unwrap();
        assert!(app.refresh_if_changed().unwrap());
        let frame = app.frame(140, 30);
        assert!(frame[1].text.contains("5 record(s)  [following]"));
        assert!(frame[6].text.contains("a later request"));
        assert_eq!(
            frame[6].attr,
            Attr::Selected,
            "following keeps the newest selected"
        );

        // The log states, then a record changed on disk.
        let path = writer.path().to_owned();
        keys(&mut app, &[Key::Esc, Key::Char('c')]);
        let frame = app.frame(160, 24);
        assert!(frame[2].text.contains("open") && frame[2].text.contains("no final checkpoint"));
        let contents = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            contents.replace("Model the bracket", "Model the bucket"),
        )
        .unwrap();
        assert!(app.refresh_if_changed().unwrap());
        let frame = app.frame(200, 24);
        assert_eq!(frame[0].attr, Attr::Bad);
        assert!(frame[0].text.contains("1 failed"));
        assert_eq!(frame[2].attr, Attr::SelectedBad);
        assert!(
            frame[2].text.contains("record hash mismatch on line 2"),
            "{}",
            frame[2].text
        );
        // Only what verified before the change is listed.
        keys(&mut app, &[Key::Enter]);
        assert!(app.frame(140, 24)[1].text.contains("1 record(s)"));
    }

    #[test]
    fn color_says_who_acted_and_what_to_trust() {
        let fixture = Fixture::new();
        let mut writer = fixture.writer();
        for event in session_events() {
            writer.append(event).unwrap();
        }
        let mut app = fixture.app();

        // Sessions: the open log's state is a warning, in the title too.
        let frame = app.frame(160, 24);
        assert_eq!(frame[0].drawn(Attr::Good), "0 verified");
        assert_eq!(
            frame[0].drawn(Attr::Warn),
            "1 open  [key from beside the logs]"
        );
        assert_eq!(frame[2].attr, Attr::Selected);
        assert_eq!(
            frame[2].attr_at(60),
            Attr::Selected,
            "a selected line is one bar"
        );

        // The flow: each event type in its color, the problem red, records
        // no checkpoint covers marked as a warning.
        keys(&mut app, &[Key::Enter, Key::Home]);
        let frame = app.frame(160, 30);
        assert_eq!(frame[2].attr, Attr::Selected);
        assert_eq!(frame[3].drawn(Attr::Bold).trim(), "input");
        assert!(frame[3].drawn(Attr::Dim).contains(":2"));
        assert_eq!(frame[4].drawn(Attr::Cyan).trim(), "tool_result");
        assert_eq!(
            frame[4].drawn(Attr::Warn).trim(),
            "",
            "the first checkpoint signs record 4"
        );
        assert!(frame[5].drawn(Attr::Bad).starts_with('!'));
        assert!(frame[5].drawn(Attr::Bad).contains("agent_error"));
        assert!(frame[5].drawn(Attr::Bad).contains("the request timed out"));
        // The preview: what covers the record, in the color of its answer.
        let signed = frame
            .iter()
            .find(|line| line.text.starts_with(" signed"))
            .unwrap();
        assert!(signed.drawn(Attr::Good).starts_with("by checkpoint 1"));
        assert_eq!(signed.drawn(Attr::Dim).trim(), "signed");
        let state = frame
            .iter()
            .find(|line| line.text.starts_with(" log state"))
            .unwrap();
        assert!(state.drawn(Attr::Warn).contains("no final checkpoint"));
        // Key hints: the key stands out from what it does.
        assert!(frame[29].drawn(Attr::Bold).starts_with("enterp"));

        // Spans never change the text, and survive a narrow terminal.
        let narrow = app.frame(50, 30);
        assert!(narrow.iter().all(|line| line.text.chars().count() <= 50));
        assert_eq!(narrow[3].drawn(Attr::Bold).trim(), "input");

        // Without color, a problem is bold and nothing else is colored.
        assert_eq!(Attr::Bad.sgr(false), "1");
        assert_eq!(Attr::Cyan.sgr(false), "0");
        assert_eq!(Attr::SelectedBad.sgr(false), "1;7");
        // With color, xshell's palette: red 160 for a problem.
        assert_eq!(Attr::Bad.sgr(true), "1;38;5;160");
    }

    #[test]
    fn frames_fit_any_terminal() {
        let fixture = Fixture::new();
        let mut writer = fixture.writer();
        for event in session_events() {
            writer.append(event).unwrap();
        }
        let mut app = fixture.app();
        for screen in [Key::Enter, Key::Enter, Key::Esc] {
            for (columns, rows) in [(200, 60), (40, 10), (10, 4), (1, 1), (80, 0)] {
                let frame = app.frame(columns, rows);
                assert_eq!(frame.len(), rows);
                assert!(
                    frame
                        .iter()
                        .all(|line| line.text.chars().count() <= columns)
                );
            }
            app.handle(screen);
        }
        assert_eq!(wrap("abcdef", 4), ["abcd", "ef"]);
        assert_eq!(fit("abcdef", 4), "abc…");
    }
}
