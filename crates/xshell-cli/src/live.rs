//! The input line while an agent turn runs (docs/steering.md). What the
//! person types there is not lost to the turn: Enter hands the message to
//! the running turn at its next step (steering, the default), or keeps it
//! for the next turn (`[agent] during_turn = "queue"`, or a model that does
//! not take messages mid-turn). A message that has not reached the model
//! shows above the input line with its state; up arrow takes a queued one
//! back for editing, and up again walks the input history.
//!
//! `//model` and `//think` open their list in the input line's place, with
//! the turn going on above it. What is chosen there, or typed out, waits
//! as the command it stands for and applies to the next turn.
//!
//! The same [`LiveTurn`] serves both paths. A daemon turn feeds it from the
//! controller input `follow_daemon_turn` already reads; a local turn reads
//! the terminal on a thread of its own ([`LocalLive`]), which lets go of
//! the terminal while an approval prompt reads a line.

use crate::choices::{self, Choices, Kind};
use crate::config::DuringTurn;
use crate::picker::Tone;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Whether a message sent during a turn steers it, as configured.
static STEER_MODE: AtomicBool = AtomicBool::new(true);
/// Whether the current model takes messages mid-turn.
static MODEL_STEERS: AtomicBool = AtomicBool::new(true);
/// Messages left from the last turn to send as the next one.
static NEXT: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Model and thinking changes made during a turn, each with the draft key
/// of its session: they wait until that session is between turns.
static SETTINGS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// Lines sent during the last turn, for the input history.
static SENT: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The input history, oldest first, as the prompt's editor has it.
static HISTORY: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Set what a message sent during a turn does (`[agent] during_turn`).
pub(crate) fn configure(mode: DuringTurn) {
    STEER_MODE.store(mode == DuringTurn::Steer, Ordering::Relaxed);
}

/// Whether the model in use takes messages mid-turn
/// (`AgentAdapter::supports_steering`).
pub(crate) fn set_model_steers(steers: bool) {
    MODEL_STEERS.store(steers, Ordering::Relaxed);
}

/// The input history to walk with the up arrow during the next turn.
pub(crate) fn set_history(entries: Vec<String>) {
    if let Ok(mut history) = HISTORY.lock() {
        *history = entries;
    }
}

/// The next thing left waiting when the last turn ended, for the session
/// with `draft_key`: each change of a setting, once the session is `idle`,
/// then each command, and messages that follow one another as one input.
pub(crate) fn take_next(draft_key: &str, idle: bool) -> Option<String> {
    if idle
        && let Ok(mut settings) = SETTINGS.lock()
        && let Some(index) = settings.iter().position(|(key, _)| key == draft_key)
    {
        return Some(settings.remove(index).1);
    }
    let mut next = NEXT.lock().ok()?;
    let messages = next.iter().take_while(|text| !is_command(text)).count();
    let taken: Vec<String> = match next.len() {
        0 => return None,
        _ => next.drain(..messages.max(1)).collect(),
    };
    Some(taken.join("\n\n"))
}

/// Whether `text` is for xshell or the shell, not the model.
fn is_command(text: &str) -> bool {
    text.starts_with("//") || text.starts_with('$')
}

/// Lines sent during the last turn, for the editor's history.
pub(crate) fn take_sent() -> Vec<String> {
    SENT.lock()
        .map(|mut sent| std::mem::take(&mut *sent))
        .unwrap_or_default()
}

/// Where a message sent during a turn goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// To the running turn.
    Steer,
    /// To the next turn, as configured.
    Queue,
    /// To the next turn, because the model does not take it mid-turn.
    QueueUnsupported,
}

pub(crate) fn route(mode: DuringTurn, model_steers: bool) -> Route {
    match (mode, model_steers) {
        (DuringTurn::Queue, _) => Route::Queue,
        (DuringTurn::Steer, true) => Route::Steer,
        (DuringTurn::Steer, false) => Route::QueueUnsupported,
    }
}

fn current_route() -> Route {
    let mode = if STEER_MODE.load(Ordering::Relaxed) {
        DuringTurn::Steer
    } else {
        DuringTurn::Queue
    };
    route(mode, MODEL_STEERS.load(Ordering::Relaxed))
}

/// A key, as the input line reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Key {
    Char(char),
    Enter,
    Backspace,
    Up,
    Down,
    Tab,
    /// Ctrl-C.
    Interrupt,
    /// Esc on its own.
    Escape,
    /// Shift+Enter (sent as Esc then Enter) or Alt+Enter: a new paragraph.
    Newline,
    /// Ctrl-U.
    ClearLine,
    /// Ctrl-W.
    DeleteWord,
}

/// Turns terminal bytes into keys. A sequence or character split across
/// reads is held until the rest arrives.
#[derive(Debug, Default)]
pub(crate) struct Keys {
    held: Vec<u8>,
}

impl Keys {
    /// Nothing more arrived: an escape held as the possible start of a
    /// sequence was the Esc key on its own.
    pub(crate) fn idle(&mut self) -> Vec<Key> {
        if self.held == [0x1b] {
            self.held.clear();
            return vec![Key::Escape];
        }
        Vec::new()
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        let mut input = std::mem::take(&mut self.held);
        input.extend_from_slice(bytes);
        let mut keys = Vec::new();
        let mut index = 0;
        while index < input.len() {
            let byte = input[index];
            match byte {
                0x03 => keys.push(Key::Interrupt),
                b'\r' | b'\n' => keys.push(Key::Enter),
                b'\t' => keys.push(Key::Tab),
                0x7f | 0x08 => keys.push(Key::Backspace),
                0x15 => keys.push(Key::ClearLine),
                0x17 => keys.push(Key::DeleteWord),
                0x1b => {
                    let rest = &input[index + 1..];
                    match rest.first() {
                        // A lone escape at the end of what arrived may be the
                        // start of a sequence.
                        None => {
                            self.held = input[index..].to_vec();
                            return keys;
                        }
                        // Esc then Enter: a new paragraph, not a send.
                        Some(b'\r' | b'\n') => {
                            keys.push(Key::Newline);
                            index += 2;
                            continue;
                        }
                        // Two escapes in one read: the first stands alone.
                        Some(0x1b) => {
                            keys.push(Key::Escape);
                            index += 1;
                            continue;
                        }
                        Some(b'[' | b'O') => {
                            let Some(end) = rest[1..]
                                .iter()
                                .position(|byte| (0x40..=0x7e).contains(byte))
                            else {
                                self.held = input[index..].to_vec();
                                return keys;
                            };
                            match rest[1 + end] {
                                b'A' => keys.push(Key::Up),
                                b'B' => keys.push(Key::Down),
                                // CSI 13;2u: Shift+Enter in the kitty encoding.
                                b'u' if &rest[1..1 + end] == b"13;2" => keys.push(Key::Newline),
                                _ => {}
                            }
                            index += 2 + end + 1;
                            continue;
                        }
                        // Escape, or Alt with a key: neither edits the line.
                        Some(_) => {
                            index += 2;
                            continue;
                        }
                    }
                }
                byte if byte < 0x20 => {}
                _ => {
                    let width = match byte {
                        0xc0..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf7 => 4,
                        _ => 1,
                    };
                    if index + width > input.len() {
                        self.held = input[index..].to_vec();
                        return keys;
                    }
                    if let Ok(text) = std::str::from_utf8(&input[index..index + width]) {
                        keys.extend(text.chars().map(Key::Char));
                    }
                    index += width;
                    continue;
                }
            }
            index += 1;
        }
        keys
    }
}

/// A message sent during the turn that has not reached the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pending {
    pub(crate) text: String,
    /// Handed to the turn and not yet taken (else queued for the next).
    pub(crate) steering: bool,
}

/// What the person did on the input line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Act {
    /// Enter, with this text.
    Send(String),
    /// Stop the turn and its subagents: Ctrl-C, Esc twice, or //stop.
    Interrupt(&'static str),
}

/// How long the first Esc waits for the second before it lapses.
pub(crate) const ESC_WINDOW: Duration = Duration::from_secs(5);

/// The input line during one turn, and the messages sent from it.
#[derive(Debug, Default)]
pub(crate) struct LiveTurn {
    keys: Keys,
    line: String,
    pending: Vec<Pending>,
    history: Vec<String>,
    /// Where in the history the up arrow has gone, counted from the newest.
    browsing: Option<usize>,
    /// The line as it was before browsing the history.
    stash: String,
    /// Whether the person has been told this turn cannot be steered.
    warned: bool,
    /// When Esc was pressed once: a second within `ESC_WINDOW` stops the
    /// turn.
    esc_at: Option<std::time::Instant>,
    /// The list open in the line's place, and the row chosen in it.
    selector: Option<(Choices, usize)>,
}

impl LiveTurn {
    pub(crate) fn new(history: Vec<String>, draft: String) -> Self {
        Self {
            history,
            line: draft,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn line(&self) -> &str {
        &self.line
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<Act> {
        let keys = self.keys.feed(bytes);
        self.act(keys)
    }

    /// Nothing was typed for a moment: a lone Esc is known for what it is,
    /// and a first Esc whose window has passed lapses.
    pub(crate) fn idle(&mut self) -> Vec<Act> {
        if self.esc_at.is_some_and(|at| at.elapsed() >= ESC_WINDOW) {
            self.esc_at = None;
        }
        let keys = self.keys.idle();
        self.act(keys)
    }

    /// Whether Esc has been pressed once and waits for the second.
    pub(crate) fn esc_armed(&self) -> bool {
        self.esc_at.is_some_and(|at| at.elapsed() < ESC_WINDOW)
    }

    /// What can change with nothing typed: the Esc hint, and the list.
    pub(crate) fn standing(&self) -> (bool, bool) {
        (self.esc_armed(), self.selector.is_some())
    }

    /// Open `kind`'s list, with a change already waiting marked on it. The
    /// thinking levels are those of a model that waits, when one does.
    fn open(&mut self, kind: Kind) {
        let switch = match kind {
            Kind::Model => None,
            Kind::Think => self.waiting(Kind::Model),
        }
        .map(|model| self.pending[model].text.as_str());
        let mut choices = choices::list(kind, switch);
        let mut chosen = choices.start;
        if let Some(switch) = switch {
            // Its own level comes with it, unless another is chosen.
            let item = &mut choices.items[chosen];
            (item.state, item.tone) = match self.waiting(kind) {
                Some(_) => (String::new(), Tone::Grey),
                None => (waits_until(switch).into(), Tone::Gold),
            };
        }
        if let Some(waiting) = self.waiting(kind)
            && let Some(index) = choices.sends.iter().position(|send| {
                send.as_deref()
                    .is_some_and(|send| choices::same(send, &self.pending[waiting].text))
            })
        {
            let item = &mut choices.items[index];
            item.state = waits_until(&self.pending[waiting].text).into();
            item.tone = Tone::Gold;
            chosen = index;
        }
        self.esc_at = None;
        self.selector = Some((choices, chosen));
    }

    /// Close the list, choosing nothing.
    pub(crate) fn close(&mut self) {
        self.selector = None;
    }

    /// A key while the list is open.
    fn choose(&mut self, key: &Key) {
        let Some((choices, chosen)) = self.selector.as_mut() else {
            return;
        };
        let count = choices.items.len();
        match key {
            Key::Up | Key::Char('k') => *chosen = (*chosen + count - 1) % count,
            Key::Down | Key::Tab | Key::Char('j') => *chosen = (*chosen + 1) % count,
            Key::Enter => {
                let kind = choices.kind;
                let send = choices.sends[*chosen].take();
                self.selector = None;
                match send {
                    Some(send) => self.set(kind, send),
                    // The one in use: whatever was to replace it is not.
                    None => {
                        if let Some(waiting) = self.waiting(kind) {
                            self.pending.remove(waiting);
                        }
                    }
                }
            }
            Key::Escape | Key::Interrupt | Key::Char('q') => self.selector = None,
            _ => {}
        }
    }

    /// Where the change of `kind` that waits is among the pending.
    fn waiting(&self, kind: Kind) -> Option<usize> {
        self.pending
            .iter()
            .position(|pending| !pending.steering && choices::setting(&pending.text) == Some(kind))
    }

    /// Have `text` change `kind` for the next turn, in place of a change
    /// already waiting. Both apply before any message, so they are first,
    /// the model ahead of its thinking: a profile brings its own level.
    fn set(&mut self, kind: Kind, text: String) {
        if let Some(waiting) = self.waiting(kind) {
            self.pending.remove(waiting);
        }
        let after = match kind {
            Kind::Model => None,
            Kind::Think => self.waiting(Kind::Model),
        };
        choices::waits(&text);
        self.pending.insert(
            after.map_or(0, |model| model + 1),
            Pending {
                text,
                steering: false,
            },
        );
    }

    fn act(&mut self, keys: Vec<Key>) -> Vec<Act> {
        let mut acts = Vec::new();
        for key in keys {
            if self.selector.is_some() {
                self.choose(&key);
                if key != Key::Interrupt {
                    continue;
                }
            }
            match key {
                // Once arms, twice within the window stops the turn.
                Key::Escape => {
                    if self.esc_armed() {
                        self.esc_at = None;
                        acts.push(Act::Interrupt("esc"));
                    } else {
                        self.esc_at = Some(std::time::Instant::now());
                    }
                }
                Key::Char(ch) => {
                    self.browsing = None;
                    self.line.push(ch);
                }
                Key::Backspace => {
                    self.browsing = None;
                    self.line.pop();
                }
                Key::ClearLine => {
                    self.browsing = None;
                    self.line.clear();
                }
                Key::DeleteWord => {
                    self.browsing = None;
                    let kept = self.line.trim_end().len();
                    let start = self.line[..kept].rfind(' ').map_or(0, |space| space + 1);
                    self.line.truncate(start);
                }
                Key::Newline => {
                    self.browsing = None;
                    self.line.push('\n');
                }
                Key::Up => self.up(),
                Key::Down => self.down(),
                Key::Enter => {
                    self.browsing = None;
                    let text = std::mem::take(&mut self.line);
                    // //stop during a turn stops it now, not after it.
                    if text.trim() == "//stop" {
                        acts.push(Act::Interrupt("//stop"));
                    } else if let Some(kind) = choices::opens(&text) {
                        remember(&text);
                        self.open(kind);
                    } else if !text.trim().is_empty() {
                        acts.push(Act::Send(text));
                    }
                }
                Key::Tab => {}
                Key::Interrupt => acts.push(Act::Interrupt("Ctrl-C")),
            }
        }
        acts
    }

    /// Up: a queued message comes back to the line for editing while the
    /// line is empty; otherwise, one step back in the input history.
    fn up(&mut self) {
        if self.browsing.is_none()
            && self.line.is_empty()
            && let Some(index) = self.pending.iter().rposition(|pending| !pending.steering)
        {
            self.line = self.pending.remove(index).text;
            return;
        }
        let next = self.browsing.map_or(0, |at| at + 1);
        if next >= self.history.len() {
            return;
        }
        if self.browsing.is_none() {
            self.stash = std::mem::take(&mut self.line);
        }
        self.browsing = Some(next);
        self.line = self.history[self.history.len() - 1 - next].clone();
    }

    fn down(&mut self) {
        match self.browsing {
            None => {}
            Some(0) => {
                self.browsing = None;
                self.line = std::mem::take(&mut self.stash);
            }
            Some(at) => {
                self.browsing = Some(at - 1);
                self.line = self.history[self.history.len() - at].clone();
            }
        }
    }

    pub(crate) fn queue(&mut self, text: String) {
        self.pending.push(Pending {
            text,
            steering: false,
        });
    }

    pub(crate) fn steering(&mut self, text: String) {
        self.pending.push(Pending {
            text,
            steering: true,
        });
    }

    /// The turn took `message`: it no longer waits.
    pub(crate) fn steered(&mut self, message: &str) {
        let index = self
            .pending
            .iter()
            .position(|pending| pending.steering && pending.text == message)
            .or_else(|| self.pending.iter().position(|pending| pending.steering));
        if let Some(index) = index {
            self.pending.remove(index);
        }
    }

    /// Say once per turn that steering did not reach it.
    fn warn_once(&mut self, text: &str) {
        if !std::mem::replace(&mut self.warned, true) {
            crate::chat::turn_notice(text);
        }
    }

    pub(crate) fn view(&self) -> crate::chat::LiveView {
        // Changes of a setting are first, and share a row.
        let settings: Vec<&str> = self
            .pending
            .iter()
            .map(|pending| &*pending.text)
            .take_while(|text| choices::setting(text).is_some())
            .collect();
        crate::chat::LiveView {
            line: self.line.clone(),
            pending: self.pending.first().map(|pending| {
                (
                    if settings.is_empty() {
                        pending.text.clone()
                    } else {
                        settings.join("  ")
                    },
                    if pending.steering {
                        "steering…"
                    } else if choices::setting(&pending.text).is_some() {
                        waits_until(&pending.text)
                    } else {
                        "queued"
                    },
                )
            }),
            more: self.pending.len().saturating_sub(settings.len().max(1)),
            steers: current_route() == Route::Steer,
            esc_armed: self.esc_armed(),
            selector: self.selector.clone(),
        }
    }

    /// The turn ended. Messages that did not reach it are sent as the next
    /// turn when it `completed`, and otherwise kept with the line typed as
    /// the session's draft, so nothing typed is sent into a turn the
    /// person did not see finish. Changes of a setting are kept for the
    /// session either way; a list still open opens again at the prompt.
    /// Returns the draft.
    pub(crate) fn finish(self, completed: bool, draft_key: &str) -> String {
        let (settings, waiting): (Vec<String>, Vec<String>) = self
            .pending
            .into_iter()
            .map(|pending| pending.text)
            .partition(|text| choices::setting(text).is_some());
        let changed = !settings.is_empty();
        if let Ok(mut held) = SETTINGS.lock() {
            held.extend(
                settings
                    .into_iter()
                    .map(|text| (draft_key.to_owned(), text)),
            );
        }
        let mut next = NEXT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if completed {
            if let Some((choices, chosen)) = self.selector {
                // With a change applied first, the rows may have moved.
                if !changed {
                    choices::open_at(chosen);
                }
                next.insert(0, choices::command(choices.kind).into());
            }
            next.extend(waiting);
            return self.line;
        }
        // What an earlier turn left had not been sent yet either.
        std::mem::take(&mut *next)
            .into_iter()
            .chain(waiting)
            .chain((!self.line.is_empty()).then_some(self.line))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// When a change of a setting that waits applies.
fn waits_until(text: &str) -> &'static str {
    if choices::same(text, choices::ADD_MODEL) {
        "after this turn"
    } else {
        "next turn"
    }
}

/// Keep `text` for the input history.
fn remember(text: &str) {
    if let Ok(mut sent) = SENT.lock() {
        sent.push(text.to_owned());
    }
}

/// Hand `text` to the running turn through `steer`, or queue it, as the
/// configuration and the model allow. A refusal is said once, and the
/// message is queued.
pub(crate) fn dispatch(
    turn: &mut LiveTurn,
    text: String,
    steer: impl FnOnce(&str) -> anyhow::Result<()>,
) {
    remember(&text);
    if let Some(kind) = choices::setting(&text) {
        turn.set(kind, text);
        return;
    }
    // A //command or a $ command is for xshell, not the model: it runs
    // when the turn ends.
    let route = if is_command(&text) {
        Route::Queue
    } else {
        current_route()
    };
    match route {
        Route::Queue => turn.queue(text),
        Route::QueueUnsupported => {
            turn.warn_once(
                "steering is not supported by this model; the message is queued for the next turn",
            );
            turn.queue(text);
        }
        Route::Steer => match steer(&text) {
            Ok(()) => {
                crate::chat::unpin_recap();
                turn.steering(text);
            }
            Err(error) => {
                turn.warn_once(&format!(
                    "the message could not steer this turn ({}); it is queued for the next turn",
                    crate::util::shown(&error)
                ));
                turn.queue(text);
            }
        },
    }
}

/// Start the input line for a turn, from the session's draft.
pub(crate) fn begin(draft_key: &str) -> LiveTurn {
    let history = HISTORY
        .lock()
        .map(|history| history.clone())
        .unwrap_or_default();
    let draft = crate::drafts::get(draft_key).unwrap_or_default();
    let mut turn = LiveTurn::new(history, draft);
    // Changes made before leaving this turn, back with it.
    if let Ok(mut settings) = SETTINGS.lock() {
        let (here, elsewhere) = std::mem::take(&mut *settings)
            .into_iter()
            .partition::<Vec<_>, _>(|(key, _)| key == draft_key);
        *settings = elsewhere;
        for (_, text) in here {
            turn.queue(text);
        }
    }
    crate::chat::live_show(turn.view());
    turn
}

/// End the input line for a turn: the rows go, and what was typed is kept
/// as the session's draft (see [`LiveTurn::finish`]).
pub(crate) fn end(turn: LiveTurn, completed: bool, draft_key: &str) {
    crate::chat::live_hide();
    let draft = turn.finish(completed, draft_key);
    crate::drafts::set(draft_key, &draft);
}

/// Something in the transcript is about to ask the person: close the list,
/// and bring the transcript down to the input line.
pub(crate) fn clear_the_way(turn: &mut LiveTurn) {
    turn.close();
    crate::chat::live_show(turn.view());
    crate::chat::close_gap(0);
}

/// What a local turn and its input thread share.
pub(crate) struct LocalShared {
    turn: Mutex<Option<LiveTurn>>,
    /// Messages for the engine to take before its next step.
    steering: Mutex<Vec<String>>,
    /// Set while an approval prompt reads the terminal.
    paused: AtomicBool,
    /// The thread has given the terminal back.
    released: AtomicBool,
    stop: AtomicBool,
}

impl LocalShared {
    /// For `TurnObserver::take_steering`.
    pub(crate) fn take_steering(&self) -> Vec<String> {
        self.steering
            .lock()
            .map(|mut steering| std::mem::take(&mut *steering))
            .unwrap_or_default()
    }

    /// The engine took `message`.
    pub(crate) fn steered(&self, message: &str) {
        if let Ok(mut turn) = self.turn.lock()
            && let Some(turn) = turn.as_mut()
        {
            turn.steered(message);
            crate::chat::live_show(turn.view());
        }
    }

    /// Let go of the terminal for a prompt that reads a line, and wait (a
    /// moment at most) until the thread has. An open list closes.
    pub(crate) fn pause(&self) {
        self.released.store(false, Ordering::Release);
        self.paused.store(true, Ordering::Release);
        let until = std::time::Instant::now() + Duration::from_millis(500);
        while !self.released.load(Ordering::Acquire) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Ok(mut turn) = self.turn.lock()
            && let Some(turn) = turn.as_mut()
        {
            clear_the_way(turn);
        }
    }

    pub(crate) fn resume(&self) {
        self.paused.store(false, Ordering::Release);
    }
}

/// The input line of a turn run in this process: a thread reads the
/// terminal while the engine runs on the caller's.
pub(crate) struct LocalLive {
    shared: Arc<LocalShared>,
    thread: Option<std::thread::JoinHandle<()>>,
    draft_key: String,
}

impl LocalLive {
    /// Start reading, or `None` when there is no chat screen to draw it in.
    pub(crate) fn start(
        cancellation: xshell_execution::CancellationFlag,
        escape_prefix: u8,
    ) -> Option<Self> {
        if !crate::chat::active() || !xshell_pty::controller_is_terminal() {
            return None;
        }
        let draft_key = crate::drafts::LOCAL.to_owned();
        let shared = Arc::new(LocalShared {
            turn: Mutex::new(Some(begin(&draft_key))),
            steering: Mutex::new(Vec::new()),
            paused: AtomicBool::new(false),
            released: AtomicBool::new(true),
            stop: AtomicBool::new(false),
        });
        let reader = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("xshell-live-input".into())
            .spawn(move || read_terminal(&reader, &cancellation, escape_prefix))
            .ok()?;
        Some(Self {
            shared,
            thread: Some(thread),
            draft_key,
        })
    }

    pub(crate) fn shared(&self) -> Arc<LocalShared> {
        Arc::clone(&self.shared)
    }

    /// Stop reading and give the terminal back; see [`end`].
    pub(crate) fn finish(mut self, completed: bool) {
        self.stop();
        let turn = self
            .shared
            .turn
            .lock()
            .ok()
            .and_then(|mut turn| turn.take());
        if let Some(turn) = turn {
            end(turn, completed, &self.draft_key);
        }
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for LocalLive {
    fn drop(&mut self) {
        self.stop();
        if self.shared.turn.lock().is_ok_and(|turn| turn.is_some()) {
            crate::chat::live_hide();
        }
    }
}

fn read_terminal(
    shared: &LocalShared,
    cancellation: &xshell_execution::CancellationFlag,
    escape_prefix: u8,
) {
    let mut input: Option<xshell_pty::ControllerInput> = None;
    while !shared.stop.load(Ordering::Acquire) {
        if shared.paused.load(Ordering::Acquire) {
            // Dropping the controller input restores the terminal's modes.
            input = None;
            shared.released.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        if input.is_none() {
            match xshell_pty::ControllerInput::acquire(escape_prefix) {
                Ok(Some(acquired)) => {
                    input = Some(acquired);
                    shared.released.store(false, Ordering::Release);
                }
                _ => return,
            }
        }
        let Some(controller) = input.as_mut() else {
            continue;
        };
        let Ok((bytes, action)) = controller.read(Duration::from_millis(50)) else {
            return;
        };
        if action == Some(xshell_pty::ControllerAction::Terminate) {
            cancel_local(cancellation, "Ctrl-]");
        }
        let Ok(mut turn) = shared.turn.lock() else {
            return;
        };
        let Some(turn) = turn.as_mut() else {
            return;
        };
        let acts = if bytes.is_empty() {
            let standing = turn.standing();
            let acts = turn.idle();
            // Nothing typed: redraw only when the Esc hint or the list
            // came or went.
            if acts.is_empty() && standing == turn.standing() {
                continue;
            }
            acts
        } else {
            turn.feed(&bytes)
        };
        for act in acts {
            match act {
                Act::Interrupt(how) => cancel_local(cancellation, how),
                Act::Send(text) => dispatch(turn, text, |message| {
                    shared
                        .steering
                        .lock()
                        .map_err(|_| anyhow::anyhow!("the turn has ended"))?
                        .push(message.to_owned());
                    Ok(())
                }),
            }
        }
        crate::chat::live_show(turn.view());
    }
    shared.released.store(true, Ordering::Release);
}

fn cancel_local(cancellation: &xshell_execution::CancellationFlag, how: &str) {
    if !cancellation.is_cancelled() {
        crate::chat::turn_notice(&format!("stopping the turn and its subagents ({how})"));
        cancellation.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_twice_stops_the_turn_and_one_esc_lapses() {
        let mut turn = LiveTurn::new(Vec::new(), String::new());
        // A lone Esc is known once nothing follows it.
        assert!(turn.feed(b"\x1b").is_empty());
        assert!(turn.idle().is_empty());
        assert!(turn.esc_armed() && turn.view().esc_armed);
        // The second within the window stops the turn.
        assert!(turn.feed(b"\x1b").is_empty());
        assert_eq!(turn.idle(), [Act::Interrupt("esc")]);
        assert!(!turn.esc_armed());
        // Two arriving together count as two.
        assert!(turn.feed(b"\x1b\x1b").is_empty());
        assert_eq!(turn.idle(), [Act::Interrupt("esc")]);
        // A first Esc lapses after the window.
        turn.feed(b"\x1b");
        turn.idle();
        turn.esc_at = Some(std::time::Instant::now() - ESC_WINDOW);
        assert!(turn.idle().is_empty());
        assert!(!turn.esc_armed());
        // An arrow is not an Esc.
        assert!(turn.feed(b"\x1b[A").is_empty());
        assert!(!turn.esc_armed());
    }

    #[test]
    fn shift_enter_starts_a_paragraph_and_enter_sends() {
        let mut turn = LiveTurn::new(Vec::new(), String::new());
        assert!(turn.feed(b"first\x1b\rsecond").is_empty());
        assert!(turn.feed(b"\x1b[13;2uthird").is_empty());
        assert_eq!(turn.feed(b"\r"), [Act::Send("first\nsecond\nthird".into())]);
    }

    #[test]
    fn stop_typed_during_a_turn_stops_it() {
        let mut turn = LiveTurn::new(Vec::new(), String::new());
        assert_eq!(turn.feed(b"//stop\r"), [Act::Interrupt("//stop")]);
        assert_eq!(turn.feed(b"//sessions\r"), [Act::Send("//sessions".into())]);
    }

    #[test]
    fn steering_is_the_default_and_falls_back_to_the_queue() {
        assert_eq!(route(DuringTurn::default(), true), Route::Steer);
        assert_eq!(route(DuringTurn::Steer, false), Route::QueueUnsupported);
        assert_eq!(route(DuringTurn::Queue, true), Route::Queue);
        assert_eq!(route(DuringTurn::Queue, false), Route::Queue);
    }

    #[test]
    fn keys_are_read_across_split_sequences_and_characters() {
        let mut keys = Keys::default();
        assert_eq!(keys.feed(b"hi\x1b"), [Key::Char('h'), Key::Char('i')]);
        assert_eq!(keys.feed(b"[A"), [Key::Up]);
        assert_eq!(
            keys.feed(b"\x1bOB\x7f\r\x03"),
            [Key::Down, Key::Backspace, Key::Enter, Key::Interrupt]
        );
        let snowman = "☃".as_bytes();
        assert!(keys.feed(&snowman[..1]).is_empty());
        assert_eq!(keys.feed(&snowman[1..]), [Key::Char('☃')]);
        // Left and right arrows do not edit the line.
        assert!(keys.feed(b"\x1b[C\x1b[D").is_empty());
    }

    #[test]
    fn enter_sends_the_line_and_an_empty_line_sends_nothing() {
        let mut turn = LiveTurn::default();
        assert!(turn.feed(b"\r").is_empty());
        assert_eq!(turn.feed(b"use rg\r"), [Act::Send("use rg".into())]);
        assert_eq!(turn.line(), "");
        assert_eq!(turn.feed(b"x\x03"), [Act::Interrupt("Ctrl-C")]);
        assert_eq!(turn.feed(b"\x15one two\x17"), []);
        assert_eq!(turn.line(), "one ");
    }

    #[test]
    fn up_recalls_the_queued_message_then_walks_the_history() {
        let mut turn = LiveTurn::new(vec!["first".into(), "second".into()], String::new());
        turn.queue("not yet".into());
        turn.steering("already sent".into());
        turn.feed(b"\x1b[A");
        assert_eq!(turn.line(), "not yet");
        // Only the steering message still waits.
        assert_eq!(turn.view().pending.unwrap().1, "steering…");
        turn.feed(b"\x15\x1b[A");
        assert_eq!(turn.line(), "second");
        turn.feed(b"\x1b[A");
        assert_eq!(turn.line(), "first");
        turn.feed(b"\x1b[A");
        assert_eq!(turn.line(), "first");
        turn.feed(b"\x1b[B\x1b[B");
        assert_eq!(turn.line(), "");
    }

    #[test]
    fn a_steered_message_stops_waiting() {
        let mut turn = LiveTurn::default();
        turn.steering("a".into());
        turn.queue("b".into());
        turn.steered("a");
        assert_eq!(turn.view().pending, Some(("b".into(), "queued")));
        assert_eq!(turn.view().more, 0);
    }

    #[test]
    fn what_waits_goes_to_the_next_turn_or_back_to_the_draft() {
        let mut turn = LiveTurn::new(Vec::new(), "typing".into());
        turn.steering("untaken".into());
        turn.queue("queued".into());
        let draft = turn.finish(false, "what-waits");
        assert_eq!(draft, "untaken queued typing");
        assert_eq!(take_next("what-waits", true), None);

        // Messages go together; a command goes by itself, in its place. A
        // changed setting goes before them all, and a list still open
        // opens again.
        let mut turn = LiveTurn::default();
        for text in ["one", "two", "//sessions", "three"] {
            turn.queue(text.into());
        }
        dispatch(&mut turn, "//think high".into(), |_| Ok(()));
        turn.feed(b"//model\r");
        assert_eq!(turn.finish(true, "what-waits"), "");
        let mut taken = Vec::new();
        while let Some(text) = take_next("what-waits", true) {
            taken.push(text);
        }
        assert_eq!(
            taken,
            [
                "//think high",
                "//model",
                "one\n\ntwo",
                "//sessions",
                "three"
            ]
        );

        // A turn stopped before all of it was sent: back to the draft.
        let mut turn = LiveTurn::default();
        turn.queue("first".into());
        turn.queue("//sessions".into());
        turn.finish(true, "what-waits");
        assert_eq!(take_next("what-waits", true).unwrap(), "first");
        assert_eq!(
            LiveTurn::default().finish(false, "what-waits"),
            "//sessions"
        );
    }

    #[test]
    fn a_setting_waits_for_its_own_session_to_be_idle() {
        let mut turn = LiveTurn::default();
        dispatch(&mut turn, "//model beta".into(), |_| {
            panic!("a setting steered")
        });
        assert_eq!(
            turn.view().pending,
            Some(("//model beta".into(), "next turn"))
        );
        // Left running, or stopped: the choice stands.
        assert_eq!(turn.finish(false, "session-a"), "");
        assert_eq!(take_next("session-b", true), None);
        assert_eq!(take_next("session-a", false), None);
        // Back in the session while its turn still runs: it shows again.
        let turn = begin("session-a");
        assert_eq!(turn.pending.len(), 1);
        turn.finish(false, "session-a");
        assert_eq!(
            take_next("session-a", true).as_deref(),
            Some("//model beta")
        );
        assert_eq!(take_next("session-a", true), None);
    }

    #[test]
    fn the_list_opens_during_a_turn_and_the_choice_waits() {
        let mut turn = LiveTurn::default();
        turn.queue("later".into());
        assert!(turn.feed(b"//thinking\r").is_empty());
        let (choices, chosen) = turn.view().selector.unwrap();
        assert_eq!((choices.kind, chosen), (Kind::Think, 0));
        // Down two (default, off, low), and choose.
        assert!(turn.feed(b"\x1b[Bj\r").is_empty());
        assert!(turn.view().selector.is_none());
        assert_eq!(
            turn.view().pending,
            Some(("//think low".into(), "next turn"))
        );
        // Opened again it is on that one, marked; another replaces it.
        turn.feed(b"//think\r");
        let (choices, chosen) = turn.view().selector.unwrap();
        assert_eq!((chosen, choices.items[2].state.as_str()), (2, "next turn"));
        turn.feed(b"\t\r");
        assert_eq!(turn.pending.len(), 2);
        assert_eq!(turn.pending[0].text, "//think medium");
        // Choosing the one in use takes the change back.
        turn.feed(b"//think\rkkk\r");
        assert_eq!(turn.pending.len(), 1);
        assert_eq!(turn.pending[0].text, "later");
        let _ = take_sent();
    }

    #[test]
    fn a_model_change_applies_before_a_change_of_its_thinking() {
        let mut turn = LiveTurn::default();
        turn.queue("later".into());
        for text in ["//think low", "//model beta", "//think high"] {
            dispatch(&mut turn, text.into(), |_| panic!("a setting steered"));
        }
        let view = turn.view();
        assert_eq!(
            view.pending,
            Some(("//model beta  //think high".into(), "next turn"))
        );
        assert_eq!(view.more, 1);
        turn.finish(false, "model-first");
        assert_eq!(take_next("model-first", true).unwrap(), "//model beta");
        assert_eq!(take_next("model-first", true).unwrap(), "//think high");
        let _ = take_sent();
    }

    #[test]
    fn a_waiting_model_brings_its_own_level_to_the_list() {
        let mut turn = LiveTurn::default();
        dispatch(&mut turn, "//model beta".into(), |_| panic!("it steered"));
        turn.feed(b"//think\r");
        let (choices, chosen) = turn.view().selector.unwrap();
        assert_eq!((chosen, choices.items[0].state.as_str()), (0, "next turn"));
        // Another level chosen for it: that one is marked instead.
        turn.feed(b"jj\r//think\r");
        let (choices, chosen) = turn.view().selector.unwrap();
        assert_eq!((chosen, choices.items[2].state.as_str()), (2, "next turn"));
        assert_eq!(choices.items[0].state, "");
        // Back on its own level, only the model waits.
        turn.feed(b"kk\r");
        assert_eq!(turn.pending.len(), 1);
        assert_eq!(turn.pending[0].text, "//model beta");
        let _ = take_sent();
    }

    #[test]
    fn esc_closes_the_list_and_not_the_turn() {
        let mut turn = LiveTurn::new(Vec::new(), String::new());
        turn.feed(b"//think\r");
        turn.feed(b"\x1b");
        assert!(turn.idle().is_empty());
        assert_eq!(turn.standing(), (false, false));
        // Typing does not reach the line under the list.
        turn.feed(b"//think\rab");
        assert!(turn.view().selector.is_some() && turn.line().is_empty());
        // Ctrl-C still stops the turn.
        assert_eq!(turn.feed(b"\x03"), [Act::Interrupt("Ctrl-C")]);
        assert!(turn.view().selector.is_none());
        let _ = take_sent();
    }

    #[test]
    fn dispatch_steers_queues_and_says_once_when_it_cannot() {
        let mut turn = LiveTurn::default();
        set_model_steers(true);
        dispatch(&mut turn, "go left".into(), |_| Ok(()));
        assert_eq!(
            turn.pending[0],
            Pending {
                text: "go left".into(),
                steering: true
            }
        );
        dispatch(&mut turn, "go right".into(), |_| anyhow::bail!("too old"));
        assert!(!turn.pending[1].steering);
        assert!(turn.warned);
        // Commands wait for the turn to end.
        dispatch(&mut turn, "//sessions".into(), |_| {
            panic!("a command steered")
        });
        dispatch(&mut turn, "$ ls".into(), |_| panic!("a command steered"));
        assert!(turn.pending[2..].iter().all(|pending| !pending.steering));
        let _ = take_sent();
    }
}
