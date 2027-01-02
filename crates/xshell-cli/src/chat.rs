//! The chat screen around the REPL, as designed: the terminal takes the
//! design's near-black background, a header bar sits on the top two rows
//! ("xshell", where the chat is, the classification, and a rule), the model
//! bar on the bottom two (a rule, then the model dot, model, status, speed,
//! time and a context gauge), and the transcript scrolls between them, set
//! in two columns, with each input shown as a white `›` line. See
//! docs/chat-screen.md.
//!
//! The REPL itself, its routes, turns, approvals and processes are
//! unchanged; this only draws around them. Full-screen programs run through
//! the PTY take the whole terminal as before, and the frame is drawn again
//! at the next prompt.

use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The prompt for agent input, in the transcript's margin.
pub(crate) const PROMPT: &str = "▌ › ";

/// The prompt to show: the framed one in the chat screen, a plain `› `
/// otherwise.
pub(crate) fn prompt() -> &'static str {
    if active() { PROMPT } else { "› " }
}
/// The transcript's left margin.
pub(crate) const MARGIN: &str = "  ";
/// Columns kept clear on the right, matching the left margin.
pub(crate) const RIGHT_PAD: usize = 2;

const RESET: &str = "\x1b[0m";
/// The design's background. Text keeps the terminal's own colour, so its
/// theme and effects apply.
const BACKGROUND: &str = "#0b0b0e";

/// Whether to style output: standard output is a terminal and colour is
/// not turned off.
pub(crate) fn styled() -> bool {
    std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
        && std::env::var("TERM").map_or(true, |term| term != "dumb")
}

fn truecolor() -> bool {
    // As on the welcome screen: 24-bit unless the terminal is one of the few
    // that show less, or XSHELL_COLOR_DEPTH says otherwise.
    matches!(
        crate::splash::colour_depth(),
        Some(crate::splash::Depth::Truecolor) | None
    )
}

/// A foreground colour, as 24-bit or 256-colour SGR.
fn fg(r: u8, g: u8, b: u8, fallback: u8) -> String {
    if truecolor() {
        format!("\x1b[38;2;{r};{g};{b}m")
    } else {
        format!("\x1b[38;5;{fallback}m")
    }
}

/// The design's text colours, with 256-colour entries; the greys lean a
/// hair warm.
/// The terminal's own text colour: where the design says white, the
/// person's theme decides (a warm foreground stays warm).
fn white() -> String {
    "\x1b[39m".to_owned()
}
fn text() -> String {
    fg(216, 216, 216, 252)
}
fn grey() -> String {
    fg(146, 142, 137, 245)
}
fn dim() -> String {
    fg(115, 111, 107, 242)
}
fn rule_colour() -> String {
    fg(34, 34, 42, 235)
}
/// The galaxy's gold (xterm 214), for `$`, approvals and their answers.
fn gold() -> String {
    fg(255, 175, 0, 214)
}
fn tool_gold() -> String {
    gold()
}

pub(crate) fn size() -> (usize, usize) {
    // SAFETY: `winsize` is plain data.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ fills `size` on a terminal descriptor.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    if ok && size.ws_col > 0 && size.ws_row > 0 {
        (usize::from(size.ws_col), usize::from(size.ws_row))
    } else {
        (80, 24)
    }
}

/// What the bars show.
#[derive(Debug, Clone, Default)]
struct Bars {
    session: String,
    cwd: String,
    model: String,
    window: Option<usize>,
}

/// What the last or current agent turn reported.
#[derive(Debug, Clone, Default)]
struct TurnStats {
    started: Option<Instant>,
    elapsed: Option<Duration>,
    /// Reply tokens over the whole turn.
    output_tokens: u64,
    /// The last request's prompt and reply: what the context held.
    context_tokens: u64,
    /// Text added since that count (the new input, the reply as it
    /// streams), in bytes: about four to a token.
    unreported_bytes: u64,
    failed: bool,
}

impl TurnStats {
    /// What the context holds now: the last reported count, plus an
    /// estimate for what has been added since.
    fn context_now(&self) -> u64 {
        self.context_tokens + self.unreported_bytes / 4
    }
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static WORKING: AtomicBool = AtomicBool::new(false);
/// An approval is waiting for the person: the model is not working.
static AWAITING: AtomicBool = AtomicBool::new(false);
/// When the current wait for an approval began, and when the last one
/// ended: the bottom row blends into the scanner and back.
static AWAIT_START: Mutex<Option<Instant>> = Mutex::new(None);
static AWAIT_END: Mutex<Option<Instant>> = Mutex::new(None);
/// What puts the cursor back after a redraw: shown where typing goes (the
/// prompt, an approval, a question), left hidden through a turn or a
/// picker.
pub(crate) fn cursor_back() -> &'static str {
    let typing = !CURSOR_HIDDEN.load(Ordering::Relaxed)
        && (!WORKING.load(Ordering::Relaxed)
            || AWAITING.load(Ordering::Relaxed)
            || ASKING.load(Ordering::Relaxed));
    if typing { "\x1b[?25h" } else { "" }
}

/// The cursor stops blinking (mode 12, reset) and keeps the shape the person
/// gave it: what moves at the prompt is the `›`. Leaving the chat gives the
/// terminal's own cursor back (DECSCUSR 0).
const STEADY_CURSOR: &str = "\x1b[?12l";
const OWN_CURSOR: &str = "\x1b[0 q";

/// A picker is open: the cursor stays hidden until it closes.
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Keep the cursor hidden (a picker draws its own choice), or let it show.
pub(crate) fn hide_cursor(hidden: bool) {
    CURSOR_HIDDEN.store(hidden, Ordering::Relaxed);
    if !hidden {
        write_now("\x1b[?25h");
    }
}

/// xshell itself is asking the person something (outside a turn): the
/// bottom row runs the waiting scanner as it does for an approval.
static ASKING: AtomicBool = AtomicBool::new(false);
/// The turn ended from the wait (cancelled at the prompt): the scanner, not
/// the galaxy, glitches back into the logo.
static ENDED_WAITING: AtomicBool = AtomicBool::new(false);
/// The output just printed already ends with a blank line.
static SPACED: AtomicBool = AtomicBool::new(false);
static BARS: Mutex<Option<Bars>> = Mutex::new(None);
static STATS: Mutex<Option<TurnStats>> = Mutex::new(None);
/// Reply tokens and turn seconds over the session, for the average speed.
static SESSION: Mutex<(u64, f64)> = Mutex::new((0, 0.0));
/// When the last turn ended, for the dot's closing animation.
static ENDED: Mutex<Option<Instant>> = Mutex::new(None);
/// Whether the model bar's animation thread is running.
static TICKING: AtomicBool = AtomicBool::new(false);

/// Whether to paint the design's near-black background (`#0b0b0e`) over
/// the terminal's own: only with `XSHELL_WELCOME_BACKGROUND=design`. By
/// default the welcome screen and the chat keep the terminal's background.
pub(crate) fn design_background() -> bool {
    std::env::var("XSHELL_WELCOME_BACKGROUND").is_ok_and(|value| value == "design")
}

/// Another screen is up (the form that adds a model): what the chat draws
/// in the background stays off it.
static AWAY: AtomicBool = AtomicBool::new(false);

/// Show another screen in place of the chat, then the chat again.
pub(crate) fn step_aside<T>(show: impl FnOnce() -> T) -> T {
    AWAY.store(true, Ordering::Relaxed);
    let shown = show();
    AWAY.store(false, Ordering::Relaxed);
    repaint();
    shown
}

/// Whether the full-screen frame is drawn.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// The frame, removed again when dropped.
pub(crate) struct FrameGuard;

impl Drop for FrameGuard {
    fn drop(&mut self) {
        leave();
    }
}

/// Start the chat screen: the full frame on a terminal, a plain header
/// elsewhere. `XSHELL_PLAIN_CHAT=1` keeps the terminal as it is.
pub(crate) fn enter(session: &str, cwd: &str, model: &str, window: Option<usize>) -> FrameGuard {
    if let Ok(mut bars) = BARS.lock() {
        *bars = Some(Bars {
            session: session.to_owned(),
            cwd: cwd.to_owned(),
            model: model.to_owned(),
            window,
        });
    }
    let plain = std::env::var_os("XSHELL_PLAIN_CHAT").is_some_and(|value| !value.is_empty());
    if !styled() || plain || !std::io::stdin().is_terminal() {
        print!("xshell  {session}  {cwd}\n\n");
        return FrameGuard;
    }
    ACTIVE.store(true, Ordering::Relaxed);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        leave();
        previous(info);
    }));
    let mut out = String::new();
    // The terminal keeps its own background, as the person set it, unless
    // XSHELL_WELCOME_BACKGROUND=design asks for the design's near-black.
    if design_background() {
        out.push_str(&format!("\x1b]11;{BACKGROUND}\x1b\\"));
    }
    // The header's facts also go in the window title: always in view at
    // the top, and no cost to the scrollback. The old title is saved and
    // put back on exit.
    out.push_str("\x1b[22;0t");
    out.push_str(&title_text());
    out.push_str("\x1b[0m\x1b[2J\x1b[H");
    out.push_str(STEADY_CURSOR);
    out.push_str(&frame_text());
    write_now(&out);
    crate::resize::watch();
    crate::glow::start();
    FrameGuard
}

/// Whether another screen is up in the chat's place.
pub(crate) fn away() -> bool {
    AWAY.load(Ordering::Relaxed)
}

/// Held while the bottom rows are drawn or moved.
pub(crate) fn drawing() -> &'static Mutex<()> {
    &DRAWING
}

/// Whether a window of `rows` rows has room for the bottom rows. In a lower
/// one the transcript has the whole screen.
pub(crate) fn has_room(rows: usize) -> bool {
    rows >= 8.max(3 + bar_rows())
}

/// How many rows the transcript has.
pub(crate) fn transcript_rows() -> usize {
    let (_, rows) = size();
    if active() && has_room(rows) {
        rows - bar_rows()
    } else {
        rows
    }
}

/// The transcript has come down over the rows a list left blank.
pub(crate) fn forget_blank_rows() {
    if let Ok(mut slack) = SLACK.lock() {
        slack.rows = 0;
    }
}

/// The bottom rows were drawn from outside: the next model bar is sent
/// whatever it says.
pub(crate) fn forget_last_bar() {
    if let Ok(mut last) = LAST_BAR.lock() {
        last.clear();
    }
}

/// The rows under the scroll region: two blank rows, the session row, the
/// rule and the model bar; subagent rows go below these.
const BAR_ROWS: usize = 5;

/// All the rows under the scroll region: the live input's and the
/// subagents' included.
pub(crate) fn bar_rows() -> usize {
    BAR_ROWS + live_rows() + extra_rows()
}

/// What the input rows show while a turn runs (docs/steering.md): the line
/// being typed, and a message sent during the turn that has not reached the
/// model yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LiveView {
    /// The line being typed.
    pub(crate) line: String,
    /// The oldest message still waiting, and its state ("queued",
    /// "steering…").
    pub(crate) pending: Option<(String, &'static str)>,
    /// How many more wait behind it.
    pub(crate) more: usize,
    /// Whether Enter steers the turn (or queues the message): the empty
    /// line's hint says which.
    pub(crate) steers: bool,
    /// Esc was pressed once: the hint says a second stops the turn.
    pub(crate) esc_armed: bool,
    /// The list open in the input line's place, and the row chosen in it.
    pub(crate) selector: Option<(crate::choices::Choices, usize)>,
}

/// The input rows while a turn runs; `None` outside a turn.
static LIVE: Mutex<Option<LiveView>> = Mutex::new(None);

/// Rows of the transcript that stay in view above an open list.
const ABOVE_SELECTOR: usize = 4;

/// The open list as the input rows show it: a rule like the one over the
/// model bar, so the transcript goes on above it, then the list. Also
/// which row has the `›`.
fn selector_rows(view: &LiveView, columns: usize, rows: usize) -> Option<(Vec<String>, usize)> {
    let (choices, chosen) = view.selector.as_ref()?;
    let room = rows.saturating_sub(BAR_ROWS + extra_rows() + ABOVE_SELECTOR + 1);
    let (mut lines, at) = crate::picker::boxed(
        choices.title,
        &choices.hint,
        &choices.items,
        *chosen,
        columns,
        room,
    );
    if lines.len() == 1 {
        return Some((lines, at));
    }
    lines.insert(
        0,
        format!("{}{}{RESET}", rule_colour(), "─".repeat(columns)),
    );
    Some((lines, at + 1))
}

/// Rows the live input takes: the input line, and the waiting message
/// above it; or the open list.
fn live_rows() -> usize {
    let Some(view) = LIVE.lock().ok().and_then(|live| live.clone()) else {
        return 0;
    };
    let (columns, rows) = size();
    if let Some((lines, _)) = selector_rows(&view, columns, rows) {
        return lines.len();
    }
    let pinned = PINNED.lock().is_ok_and(|pinned| pinned.is_some());
    1 + usize::from(view.pending.is_some()) + usize::from(pinned)
}

/// Show (or update) the input rows during a turn. Rows are added or taken
/// away as a waiting message comes and goes, the transcript moving up out
/// of their way; otherwise only the input rows are drawn again.
pub(crate) fn live_show(view: LiveView) {
    if !active() {
        return;
    }
    let before = bar_rows();
    let choosing = view.selector.is_some();
    let line = view.line.clone();
    let (changed, chose) = LIVE
        .lock()
        .map(|mut live| {
            let changed = live.as_ref() != Some(&view);
            let chose = live.as_ref().is_some_and(|live| live.selector.is_some());
            *live = Some(view);
            (changed, chose)
        })
        .unwrap_or((false, false));
    if choosing != chose {
        crate::glow::turn(if choosing {
            crate::glow::Tone::Person
        } else {
            crate::glow::Tone::Model
        });
    }
    crate::glow::typing(&line);
    let after = bar_rows();
    if after != before {
        relayout();
        // The rows given back are blank until the transcript reaches them.
        if let Ok(mut slack) = SLACK.lock()
            && after < before
        {
            slack.open(before - after);
        }
    } else if changed {
        redraw_live();
    }
}

/// The turn ended: the input rows go, and the transcript has its rows back.
pub(crate) fn live_hide() {
    let rows = live_rows();
    if let Ok(mut live) = LIVE.lock()
        && live.take().is_some_and(|live| live.selector.is_some())
    {
        crate::glow::turn(crate::glow::Tone::Model);
    }
    // Drawn for a new size instead, the transcript is down already.
    if relayout() {
        close_gap(rows.saturating_sub(1));
    }
}

/// Rows under the transcript known to be blank: a list was open there, and
/// closed. Opening one again takes these first, so doing it over and over
/// does not push the transcript away; what is written uses them up.
struct Slack {
    rows: usize,
    /// The furthest right the cursor can be.
    column: usize,
}

static SLACK: Mutex<Slack> = Mutex::new(Slack { rows: 0, column: 0 });

impl Slack {
    fn open(&mut self, rows: usize) {
        self.rows += rows;
        // Where the text stopped is not known: at worst, a full row.
        self.column = usize::MAX;
    }

    /// `text` is about to be written. Counts the most rows it can take:
    /// one too few would let a list cover text.
    fn spend(&mut self, text: &str, columns: usize) {
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if self.rows == 0 {
                return;
            }
            match ch {
                '\x1b' => {
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) && next != '[' {
                            break;
                        }
                    }
                }
                '\n' => {
                    self.rows -= 1;
                    self.column = 0;
                }
                '\r' => self.column = 0,
                '\t' => self.column = self.column.saturating_add(8),
                ch if ch.is_control() => {}
                ch => {
                    let width = if ch.is_ascii() { 1 } else { 2 };
                    if self.column.saturating_add(width) > columns {
                        self.rows -= 1;
                        self.column = 0;
                    }
                    self.column += width;
                }
            }
        }
    }
}

/// Write to the transcript during a turn.
fn write_transcript(text: &str) {
    // Held for both, so a list opening meanwhile sees the rows left.
    let mut out = crate::resize::transcript();
    if let Ok(mut slack) = SLACK.lock() {
        slack.spend(text, size().0);
    }
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// The input rows are gone: bring the transcript down over the blank rows a
/// list left under it, and `more` it had until now, so the prompt comes
/// right under the reply.
pub(crate) fn close_gap(more: usize) {
    crate::resize::refit();
    let _drawing = DRAWING.lock();
    let mut out = std::io::stdout().lock();
    let rows = SLACK
        .lock()
        .map_or(0, |mut slack| std::mem::take(&mut slack.rows))
        + more;
    if rows == 0 || !active() {
        return;
    }
    let _ = out
        .write_all(format!("\x1b7\x1b[1;1H{}\x1b8\x1b[{rows}B", "\x1bM".repeat(rows)).as_bytes());
    let _ = out.flush();
}

/// Where the input rows' `›` is on the screen, from 1.
fn live_mark() -> Option<(usize, usize)> {
    let view = LIVE.lock().ok().and_then(|live| live.clone())?;
    let (columns, rows) = size();
    if !has_room(rows) {
        return None;
    }
    let foot = rows - extra_rows() - 5;
    let row = match selector_rows(&view, columns, rows) {
        Some((lines, at)) => foot + 1 + at - lines.len(),
        None => foot,
    };
    Some((row, MARGIN.len() + 1))
}

/// The colour the input rows' `›` was last given by the glow.
static LIVE_GLOW: Mutex<String> = Mutex::new(String::new());

/// Give the input rows' `›` the glow's colour now, while a turn runs.
pub(crate) fn recolour_live() {
    let _drawing = DRAWING.lock();
    if !crate::resize::fits() {
        return;
    }
    let Some((row, column)) = live_mark() else {
        return;
    };
    let colour = crate::glow::colour();
    if let Ok(mut last) = LIVE_GLOW.lock() {
        if *last == colour {
            return;
        }
        last.clone_from(&colour);
    }
    write_now(&format!(
        "\x1b7\x1b[{row};{column}H\x1b[1m{colour}›\x1b[0m\x1b8"
    ));
}

/// Draw the input rows in place.
fn redraw_live() {
    let Some(view) = LIVE.lock().ok().and_then(|live| live.clone()) else {
        return;
    };
    let _drawing = DRAWING.lock();
    let (columns, rows) = size();
    if !has_room(rows) || !crate::resize::fits() {
        return;
    }
    let base = rows - extra_rows();
    write_now(&format!(
        "\x1b[?25l\x1b7{CUT_ROWS}{}{WRAP_ROWS}\x1b8{}",
        live_body(&view, columns, base),
        cursor_back()
    ));
}

/// The input rows at their places, above the two blank rows over the
/// session row: the input line on the row the prompt takes between turns
/// (`base - 5`), a waiting message above it, and a pinned recap above that.
/// The rows grow upward, so the input line holds still.
fn live_body(view: &LiveView, columns: usize, base: usize) -> String {
    let mut row = base - 5;
    if let Some((lines, _)) = selector_rows(view, columns, size().1) {
        let top = row + 1 - lines.len();
        let mut out = format!("\x1b[{};1H\x1b[2K", base - 4);
        for (offset, line) in lines.iter().enumerate() {
            out.push_str(&format!(
                "\x1b[{};1H\x1b[2K{}",
                top + offset,
                clip(line, columns)
            ));
        }
        return out;
    }
    let mut out = format!(
        "\x1b[{row};1H\x1b[2K{}",
        clip(&live_input_line(view, columns), columns)
    );
    // After one Esc, the row under the line says what a second does; the
    // line and what is typed on it stay as they are.
    let below = if view.esc_armed {
        esc_hint()
    } else {
        String::new()
    };
    out.push_str(&format!("\x1b[{};1H\x1b[2K{below}", base - 4));
    if let Some((text, state)) = &view.pending {
        row -= 1;
        out.push_str(&format!(
            "\x1b[{row};1H\x1b[2K{}",
            clip(&pending_line(text, state, view.more, columns), columns)
        ));
    }
    if let Some((title, summary)) = PINNED.lock().ok().and_then(|pinned| pinned.clone()) {
        row -= 1;
        out.push_str(&format!(
            "\x1b[{row};1H\x1b[2K{}",
            clip(&recap_line(&title, &summary, columns), columns)
        ));
    }
    out
}

/// The row under the input line after one Esc during a turn.
fn esc_hint() -> String {
    if styled() {
        format!("{MARGIN}{}esc again to stop the turn{RESET}", dim())
    } else {
        format!("{MARGIN}esc again to stop the turn")
    }
}

/// The input line during a turn: the prompt as it stands between turns,
/// the text typed (its end, when it is longer than the row), and a block
/// where the next character goes. The terminal's own cursor stays with the
/// transcript, which is still being written.
pub(crate) fn live_input_line(view: &LiveView, columns: usize) -> String {
    let room = columns
        .saturating_sub(PROMPT.chars().count() + RIGHT_PAD + 2)
        .max(4);
    // A new paragraph shows as ↵ on the one row the line has.
    let chars: Vec<char> = view
        .line
        .chars()
        .map(|ch| if ch == '\n' { '↵' } else { ch })
        .filter(|ch| !ch.is_control())
        .collect();
    let shown: String = if chars.len() > room {
        std::iter::once('…')
            .chain(chars[chars.len() - (room - 1)..].iter().copied())
            .collect()
    } else {
        chars.iter().collect()
    };
    if !styled() {
        return format!("› {shown}_");
    }
    let hint = if view.line.is_empty() && !view.esc_armed {
        let hint = if view.steers {
            "type to steer the agent"
        } else {
            "type a message for the next turn"
        };
        format!(" {}{hint}{RESET}", dim())
    } else {
        String::new()
    };
    format!(
        "\x1b[1m▌{RESET} \x1b[1m{}›{RESET} {shown}\x1b[7m \x1b[27m{hint}",
        crate::glow::colour()
    )
}

/// A message waiting to reach the model: grey, in the margin, with its
/// state at the right margin.
pub(crate) fn pending_line(text: &str, state: &str, more: usize, columns: usize) -> String {
    let state = if more > 0 {
        format!("{state} +{more}")
    } else {
        state.to_owned()
    };
    let one_line: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let room = columns
        .saturating_sub(MARGIN.len() + 2 + RIGHT_PAD + state.chars().count() + 3)
        .max(4);
    let shown: String = if one_line.chars().count() > room {
        let mut cut: String = one_line.chars().take(room - 1).collect();
        cut.push('…');
        cut
    } else {
        one_line
    };
    let gap = columns
        .saturating_sub(
            MARGIN.len() + 2 + shown.chars().count() + state.chars().count() + RIGHT_PAD,
        )
        .max(1);
    if !styled() {
        return format!("{MARGIN}› {shown}{}{state}", " ".repeat(gap));
    }
    format!(
        "{MARGIN}{}› {shown}{RESET}{}{}{state}{RESET}",
        grey(),
        " ".repeat(gap),
        dim()
    )
}

/// A message sent during the turn reached the model: it joins the
/// transcript as an input, where the turn took it.
pub(crate) fn echo_steered(text: &str) {
    if !active() {
        std::println!("› {}", xshell_view::sanitize_terminal_text(text));
        return;
    }
    let lead = if AT_LINE_START.swap(true, Ordering::Relaxed) {
        "\n"
    } else {
        "\n\n"
    };
    let clean = xshell_view::sanitize_terminal_text(text);
    write_transcript(&format!("\x1b[0m{lead}{}\n", input_lines(&clean, size().0)));
}

/// A note from xshell during a turn, in the margin, on a line of its own
/// even when the reply has stopped mid-line.
pub(crate) fn turn_notice(text: &str) {
    if active() {
        let lead = if AT_LINE_START.swap(true, Ordering::Relaxed) {
            ""
        } else {
            "\n"
        };
        write_transcript(&after_input(&format!(
            "{lead}{TOOL_INDENT}{}{text}{RESET}\n",
            grey()
        )));
    } else {
        std::eprintln!("xshell: {text}");
    }
}

/// An input xshell sends on the person's behalf (a message queued during the
/// last turn): shown as if typed at the prompt.
pub(crate) fn show_input(line: &str) {
    if !active() {
        std::println!("› {line}");
        return;
    }
    let clean = xshell_view::sanitize_terminal_text(line);
    crate::resize::refit();
    write_now(&format!("\x1b[0m{}\n", input_lines(&clean, size().0)));
    SPACED.store(false, Ordering::Relaxed);
}

/// The session whose recap the chat shows: the local daemon's socket and
/// the session's id.
static RECAP_WATCH: Mutex<Option<(std::path::PathBuf, String)>> = Mutex::new(None);
static RECAP_WATCHING: AtomicBool = AtomicBool::new(false);

/// Follow the active session's recap (docs/recap.md): xshelld writes one
/// once the session has been idle a while, and the chat shows it above the
/// input, as it does a session's recap on switching to it. Only for a
/// session on this machine; `None` stops showing them.
pub(crate) fn watch_recaps(target: Option<(std::path::PathBuf, String)>) {
    if !active() {
        return;
    }
    if let Ok(mut watch) = RECAP_WATCH.lock() {
        *watch = target;
    }
    if RECAP_WATCHING.swap(true, Ordering::Relaxed) {
        return;
    }
    let every = std::env::var("XSHELL_RECAP_WATCH_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or(Duration::from_secs(5), Duration::from_secs);
    std::thread::spawn(move || {
        // The recap last shown, and for which session.
        let mut shown: Option<(String, u64)> = None;
        while active() {
            std::thread::sleep(every);
            let Some((socket, session_id)) =
                RECAP_WATCH.lock().ok().and_then(|watch| watch.clone())
            else {
                continue;
            };
            if ASKING.load(Ordering::Relaxed) {
                continue;
            }
            let recap = xshell_session::SessionClient::connect(&socket, env!("CARGO_PKG_VERSION"))
                .and_then(|mut client| client.list())
                .ok()
                .and_then(|sessions| {
                    sessions
                        .into_iter()
                        .find(|session| session.id == session_id)
                })
                .and_then(|session| session.recap);
            let Some(recap) = recap else {
                continue;
            };
            let key = (session_id.clone(), recap.made_at_unix_ms);
            if shown.as_ref() == Some(&key) {
                continue;
            }
            shown = Some(key);
            if WORKING.load(Ordering::Relaxed) {
                // Through a long turn it stays at the foot of the screen,
                // and goes into the transcript when the turn ends.
                pin_recap(&recap.title, &recap.summary);
            } else {
                show_recap(&recap.title, &recap.summary);
            }
        }
        RECAP_WATCHING.store(false, Ordering::Relaxed);
    });
}

/// A recap made while a turn runs, held at the foot of the screen (the
/// first of the blank rows above the session row) until the turn ends.
static PINNED: Mutex<Option<(String, String)>> = Mutex::new(None);

fn pin_recap(title: &str, summary: &str) {
    let before = bar_rows();
    if let Ok(mut pinned) = PINNED.lock() {
        *pinned = Some((title.to_owned(), summary.to_owned()));
    }
    // Over the live input line it takes a row of its own.
    if bar_rows() != before {
        relayout();
        return;
    }
    let (columns, rows) = size();
    if !has_room(rows) {
        return;
    }
    let _drawing = DRAWING.lock();
    if !crate::resize::fits() {
        return;
    }
    write_now(&format!(
        "\x1b[?25l{}{}",
        bars_text(columns, rows),
        cursor_back()
    ));
}

/// The turn ended, or the person sent a message during it: a pinned recap
/// goes into the transcript, under the reply so far, and leaves the foot of
/// the screen. A reply that stopped mid-line keeps its line.
pub(crate) fn unpin_recap() {
    let before = bar_rows();
    let Some((title, summary)) = PINNED.lock().ok().and_then(|mut pinned| pinned.take()) else {
        return;
    };
    let (columns, rows) = size();
    // On a line of its own with a blank row above it, wrapped like the
    // rest of the thread.
    let lead = if AT_LINE_START.swap(true, Ordering::Relaxed) {
        "\r\x1b[K\n"
    } else {
        "\n\n"
    };
    if recap_is_new(&title, &summary) {
        let body: String = recap_lines(&title, &summary, columns)
            .iter()
            .map(|line| format!("{line}\x1b[K\n"))
            .collect();
        write_transcript(&format!("{lead}{body}"));
    }
    // Over the live input line it had a row of its own, which goes.
    if bar_rows() != before {
        relayout();
        return;
    }
    let _drawing = DRAWING.lock();
    if !has_room(rows) || !crate::resize::fits() {
        return;
    }
    write_now(&format!(
        "\x1b[?25l{}{}",
        bars_text(columns, rows),
        cursor_back()
    ));
}

/// The recap row: a grey bar in the margin, then "Recap: " and the title
/// in bold, then the sentence, all grey, cut with … to fit between the
/// margins.
pub(crate) fn recap_line(title: &str, summary: &str, columns: usize) -> String {
    let room = columns.saturating_sub(MARGIN.len() + RIGHT_PAD);
    let head = format!("Recap: {title}.");
    let head_shown: String = head.chars().take(room).collect();
    let left = room.saturating_sub(head_shown.chars().count());
    let rest = format!(" {summary}");
    let rest = if rest.chars().count() <= left {
        rest
    } else if left == 0 {
        String::new()
    } else {
        let mut cut: String = rest.chars().take(left - 1).collect();
        cut.push('…');
        cut
    };
    if !styled() {
        return format!("{MARGIN}{head_shown}{rest}");
    }
    format!(
        "{}▌{RESET} \x1b[1m{}{head_shown}{RESET}{}{rest}{RESET}",
        fg(110, 106, 101, 243),
        grey(),
        grey()
    )
}

/// A recap as the transcript shows it: wrapped like the rest of the
/// thread. A grey bar in the margin of every row, "Recap: " and the title
/// in bold, then the sentence, all grey; rows break at spaces.
pub(crate) fn recap_lines(title: &str, summary: &str, columns: usize) -> Vec<String> {
    let room = columns.saturating_sub(MARGIN.len() + RIGHT_PAD).max(20);
    let head = format!("Recap: {title}.");
    let bold_words = head.split_whitespace().count();
    let words: Vec<&str> = head
        .split_whitespace()
        .chain(summary.split_whitespace())
        .collect();
    let mut rows: Vec<Vec<(usize, &str)>> = vec![Vec::new()];
    let mut width = 0;
    for (index, word) in words.iter().enumerate() {
        let length = word.chars().count();
        if width > 0 && width + 1 + length > room {
            rows.push(Vec::new());
            width = 0;
        }
        width += if width > 0 { 1 } else { 0 } + length;
        if let Some(row) = rows.last_mut() {
            row.push((index, word));
        }
    }
    let styled = styled();
    rows.into_iter()
        .map(|row| {
            let mut line = if styled {
                format!("{}▌{RESET} ", fg(110, 106, 101, 243))
            } else {
                MARGIN.to_owned()
            };
            for (position, (index, word)) in row.iter().enumerate() {
                if position > 0 {
                    line.push(' ');
                }
                if !styled {
                    line.push_str(word);
                } else if *index < bold_words {
                    line.push_str(&format!("\x1b[1m{}{word}{RESET}", grey()));
                } else {
                    line.push_str(&format!("{}{word}{RESET}", grey()));
                }
            }
            line
        })
        .collect()
}

/// The recap last put in the transcript, so the same one is not shown twice
/// (a turn's pinned recap, then the idle one after it, can say the same).
static LAST_RECAP: Mutex<String> = Mutex::new(String::new());

/// Whether `title` and `summary` are new to the transcript; remembers them.
fn recap_is_new(title: &str, summary: &str) -> bool {
    let text = format!("{title}\n{summary}");
    LAST_RECAP.lock().is_ok_and(|mut last| {
        if *last == text {
            false
        } else {
            *last = text;
            true
        }
    })
}

/// Put the recap row above the line being typed, leaving that line and
/// the cursor as they are. The scroll region moves up two rows (index at
/// its foot, which every terminal does), the input line with it; then two
/// rows open above the input, pushing it back down, and the recap goes in
/// the first. The cursor is saved again before each restore, since some
/// terminals restore a saved cursor only once.
fn show_recap(title: &str, summary: &str) {
    crate::resize::refit();
    let (columns, rows) = size();
    if !has_room(rows) || !recap_is_new(title, summary) {
        return;
    }
    let lines = recap_lines(title, summary, columns);
    // A blank row above the recap, its rows, and a blank row under it.
    let open = lines.len() + 2;
    let foot = rows - bar_rows();
    // A line that takes several rows moves whole.
    let up = open + crate::resize::typed_above();
    if up + 1 >= foot {
        return;
    }
    let body: String = lines
        .iter()
        .map(|line| format!("{line}\x1b[K"))
        .collect::<Vec<_>>()
        .join("\r\n");
    write_now(&format!(
        "\x1b[?25l\x1b7\x1b[{foot};1H{}\x1b8\x1b7\x1b[{up}A\r\x1b[{open}L\x1b[1B{body}\x1b8{}",
        "\x1bD".repeat(open),
        cursor_back()
    ));
}

/// The terminal's width.
pub(crate) fn columns() -> usize {
    size().0
}

/// The margins a program's output keeps in the chat screen; none outside it.
pub(crate) fn inset() -> xshell_pty::Inset {
    if active() {
        xshell_pty::Inset {
            left: MARGIN.len() as u16,
            right: RIGHT_PAD as u16,
        }
    } else {
        xshell_pty::Inset::default()
    }
}

/// Print `text` from xshell itself (a list, a status) inside the margin,
/// each line set in like the transcript; plain outside the chat screen.
pub(crate) fn say(text: &str) {
    if active() {
        emit(&set_in(text), false);
    } else {
        std::println!("{text}");
    }
}

/// As [`say`], for errors and warnings: standard error.
pub(crate) fn say_err(text: &str) {
    if active() {
        emit(&set_in(text), true);
    } else {
        std::eprintln!("{text}");
    }
}

/// Write `text` from xshell itself (every `print!`, `println!`, `eprint!`
/// and `eprintln!` in this crate comes here) keeping the chat's left
/// margin, whatever wrote it. The writer knows, across all its callers,
/// whether the cursor is at the start of a line; there, the margin goes in
/// before the first visible character, after any colour codes, unless the
/// line is already set in by at least the margin or moves the cursor
/// itself (a carriage return). Outside the chat screen, text goes as it is.
pub(crate) fn emit(text: &str, to_err: bool) {
    if !active() {
        if to_err {
            std::eprint!("{text}");
        } else {
            std::print!("{text}");
            let _ = std::io::stdout().flush();
        }
        return;
    }
    let text = after_input(text);
    let mut at_start = AT_LINE_START.load(Ordering::Relaxed);
    let out = margined(&text, &mut at_start);
    AT_LINE_START.store(at_start, Ordering::Relaxed);
    if to_err {
        let _transcript = crate::resize::transcript();
        if let Ok(mut slack) = SLACK.lock() {
            slack.spend(&out, size().0);
        }
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(out.as_bytes());
        let _ = err.flush();
    } else {
        write_transcript(&out);
    }
}

/// `text` with the margin put in at each line start; `at_start` says
/// whether the cursor starts at one, and is left saying whether it ends
/// at one.
fn margined(text: &str, at_start: &mut bool) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while !rest.is_empty() {
        let (line, newline) = match rest.find('\n') {
            Some(at) => (&rest[..at], true),
            None => (rest, false),
        };
        rest = if newline { &rest[line.len() + 1..] } else { "" };
        if *at_start && !line.is_empty() && !line.starts_with('\r') {
            // Past any colour codes to the first thing shown.
            let mut lead = 0;
            let bytes = line.as_bytes();
            while bytes.get(lead) == Some(&0x1b) && bytes.get(lead + 1) == Some(&b'[') {
                match bytes[lead + 2..]
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                {
                    Some(end) => lead += 2 + end + 1,
                    None => break,
                }
            }
            let spaces = line[lead..].len() - line[lead..].trim_start_matches(' ').len();
            let shows = !line[lead..].is_empty();
            out.push_str(&line[..lead]);
            if shows && spaces < MARGIN.len() {
                out.push_str(&MARGIN[spaces..]);
            }
            out.push_str(&line[lead..]);
        } else {
            out.push_str(line);
        }
        let visible = line.chars().any(|ch| !ch.is_control() && ch != '\x1b');
        if newline {
            out.push('\n');
            *at_start = true;
        } else if visible {
            *at_start = false;
        }
    }
    out
}

/// `text` with each line moved in past the margin, and a line too long for
/// the room between the margins wrapped at spaces, its rest set in under
/// its start. A line that moves the cursor itself (a carriage return) or
/// carries colour is left as it is.
fn set_in(text: &str) -> String {
    set_in_width(
        text,
        size().0.saturating_sub(MARGIN.len() + RIGHT_PAD).max(20),
    )
}

fn set_in_width(text: &str, room: usize) -> String {
    let mut out = String::new();
    for line in text.split('\n') {
        if line.is_empty() || line.starts_with('\r') || line.contains('\x1b') {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        // The line's own indent, at least the margin; rows it wraps onto
        // start there too.
        let words = line.trim_start();
        let indent = (line.len() - words.len()).max(MARGIN.len());
        let prefix = " ".repeat(indent);
        let fits = (room + MARGIN.len()).saturating_sub(indent).max(10);
        let mut row = String::new();
        for word in words.split(' ') {
            let width = row.chars().count();
            if width > 0 && width + 1 + word.chars().count() > fits {
                out.push_str(&prefix);
                out.push_str(&row);
                out.push('\n');
                row.clear();
            } else if width > 0 {
                row.push(' ');
            }
            row.push_str(word);
        }
        out.push_str(&prefix);
        out.push_str(&row);
        out.push('\n');
    }
    out
}

/// Draw the bars again after a full-screen program has had the terminal.
pub(crate) fn repaint() {
    crate::resize::repaint();
}

/// Put the terminal back now, before this process is replaced.
pub(crate) fn leave_now() {
    leave();
}

fn leave() {
    if !ACTIVE.swap(false, Ordering::Relaxed) {
        return;
    }
    WORKING.store(false, Ordering::Relaxed);
    let (_, rows) = size();
    // The background goes back only if it was painted.
    let background = if design_background() {
        "\x1b]111\x1b\\"
    } else {
        ""
    };
    write_now(&format!(
        "\x1b[r\x1b[{rows};1H\x1b[0m{background}{OWN_CURSOR}\x1b[23;0t\n"
    ));
}

pub(crate) fn write_now(text: &str) {
    if AWAY.load(Ordering::Relaxed) {
        return;
    }
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// The scroll region, the bars, and the cursor at the foot of the
/// transcript.
fn frame_text() -> String {
    let (columns, rows) = size();
    crate::resize::drawn(columns, rows);
    if !has_room(rows) {
        return format!("\x1b[r\x1b[{rows};1H");
    }
    // The transcript region starts at the top row: lines scrolled off a
    // region that starts lower are dropped, not kept in the scrollback.
    // A blank row between the transcript and the bar pads the input.
    let mut out = format!("\x1b[1;{}r", rows - bar_rows());
    out.push_str(&bars_text(columns, rows));
    out.push_str(&format!("\x1b[{};1H", rows - bar_rows()));
    out
}

/// The window title: xshell, the session, the directory and the model.
fn title_text() -> String {
    let bars = BARS
        .lock()
        .ok()
        .and_then(|bars| bars.clone())
        .unwrap_or_default();
    let clean = |text: &str| -> String { text.chars().filter(|ch| !ch.is_control()).collect() };
    let state = if AWAITING.load(Ordering::Relaxed) {
        " · waiting"
    } else if WORKING.load(Ordering::Relaxed) {
        " · thinking"
    } else {
        ""
    };
    format!(
        "\x1b]2;xshell · {} · {} · {}{state}\x1b\\",
        clean(&bars.session),
        clean(&bars.cwd),
        clean(&bars.model)
    )
}

/// The title last set, so it is only sent again when it changes.
static TITLE: Mutex<String> = Mutex::new(String::new());

/// Set the window title if what it says has changed.
fn set_title() {
    let title = title_text();
    if let Ok(mut last) = TITLE.lock()
        && *last != title
    {
        write_now(&title);
        *last = title;
    }
}

/// The row above the rule: where the chat is, from the margin (above
/// "xshell" on the bottom row), and the classification on the right.
fn header_line(columns: usize) -> String {
    let bars = BARS
        .lock()
        .ok()
        .and_then(|bars| bars.clone())
        .unwrap_or_default();
    let place = format!("{}  {}", bars.session, bars.cwd);
    let label = "Unclassified";
    // From the margin, above "xshell".
    let used = MARGIN.len() + place.chars().count();
    let lead = MARGIN;
    let header = if used + label.len() + 3 <= columns {
        format!(
            "{lead}{}{place}{RESET}{}{}{label}{RESET}",
            fg(170, 166, 161, 248),
            " ".repeat(columns - used - label.len() - 2),
            fg(80, 76, 73, 239),
        )
    } else {
        format!("{lead}{}{place}{RESET}", fg(170, 166, 161, 248))
    };
    clip(&header, columns)
}

/// The bottom five rows: two blank rows under the input, the header, a
/// rule, and the model bar.
fn bars_text(columns: usize, rows: usize) -> String {
    format!("\x1b7{}\x1b8", bars_body(columns, rows))
}

/// Around rows drawn at their places. A row on its way while the window
/// gets narrower would wrap at the bottom and scroll the screen from under
/// the saved cursor; so it is cut instead.
const CUT_ROWS: &str = "\x1b[?7l";
const WRAP_ROWS: &str = "\x1b[?7h";

/// The bottom rows, drawn at their places; the cursor is left on the
/// bottom row. `bars_text` saves and restores the cursor around it.
pub(crate) fn bars_body(columns: usize, rows: usize) -> String {
    let bars = BARS
        .lock()
        .ok()
        .and_then(|bars| bars.clone())
        .unwrap_or_default();
    let rule = format!("{}{}{RESET}", rule_colour(), "─".repeat(columns));
    // The model bar's row: the bottom one, unless subagents are listed
    // under it.
    let base = rows - extra_rows();
    let pinned = PINNED
        .lock()
        .ok()
        .and_then(|pinned| pinned.clone())
        .map(|(title, summary)| recap_line(&title, &summary, columns))
        .unwrap_or_default();
    // During a turn the pinned recap is drawn with the input rows, above
    // the input line, and both blank rows stay blank.
    let live = LIVE.lock().ok().and_then(|live| live.clone());
    let pinned = match &live {
        // After one Esc this row says what a second does.
        Some(view) if view.esc_armed => esc_hint(),
        Some(_) => String::new(),
        None => pinned,
    };
    let mut out = format!(
        "{CUT_ROWS}\x1b[{};1H\x1b[2K{pinned}\x1b[{};1H\x1b[2K\x1b[{};1H{}\x1b[K\x1b[{};1H\x1b[2K{}",
        base - 4,
        base - 3,
        base - 2,
        header_line(columns),
        base - 1,
        clip(&rule, columns),
    );
    if let Some(view) = &live {
        out.push_str(&live_body(view, columns, base));
    }
    for (offset, line) in model_rows(&bars, columns).iter().enumerate() {
        out.push_str(&format!(
            "\x1b[{};1H{}\x1b[K",
            base + offset,
            clip(line, columns)
        ));
    }
    out.push_str(WRAP_ROWS);
    out
}

/// Draw the frame again: before each prompt, since a program run through
/// the PTY may have reset the scroll region or the size may have changed.
/// A blank line separates the next input from what came before.
pub(crate) fn before_prompt(first: bool) {
    if !active() {
        if !first {
            println!();
        }
        return;
    }
    AT_LINE_START.store(true, Ordering::Relaxed);
    crate::resize::refit();
    set_title();
    // The prompt is where typing goes: the cursor shows there.
    let mut out = String::from(RESET);
    // A program run through the PTY may have set it blinking.
    out.push_str("\x1b[?25h");
    out.push_str(STEADY_CURSOR);
    out.push_str(&frame_text());
    crate::glow::prompting();
    // One blank row before the next input; a reply already ends with one,
    // so it gets two.
    SPACED.store(false, Ordering::Relaxed);
    if !first {
        out.push('\n');
    }
    write_now(&out);
}

/// Show the input just entered as a white `›` line, as the design draws
/// earlier inputs: the shell's `$` in gold.
pub(crate) fn echo_input(line: &str, prompt: &str) {
    if !active() || line.is_empty() {
        return;
    }
    crate::resize::refit();
    let (columns, _) = size();
    // The rows the line editor used: the prompt and the first paragraph,
    // then each further paragraph on rows of its own.
    let rows: usize = line
        .split('\n')
        .enumerate()
        .map(|(index, paragraph)| {
            let width = paragraph.chars().count()
                + if index == 0 {
                    prompt.chars().count()
                } else {
                    0
                };
            width.div_ceil(columns.max(1)).max(1)
        })
        .sum();
    write_now(&format!(
        "\x1b[0m\x1b[{rows}F{}\n",
        input_lines(line, columns)
    ));
    // A blank line under the input, as above it.
    SPACED.store(false, Ordering::Relaxed);
    AFTER_INPUT.store(true, Ordering::Relaxed);
}

/// An input was just echoed: whatever is printed next (a reply, a tool
/// call, a subagent, a note) starts after exactly one blank line.
static AFTER_INPUT: AtomicBool = AtomicBool::new(false);

/// `text` as the first output after an input: exactly one blank line
/// before it. Unchanged once something has been printed after the input.
fn after_input(text: &str) -> std::borrow::Cow<'_, str> {
    if !AFTER_INPUT.load(Ordering::Relaxed) || !text.chars().any(|ch| !ch.is_whitespace()) {
        return std::borrow::Cow::Borrowed(text);
    }
    AFTER_INPUT.store(false, Ordering::Relaxed);
    // The cursor is at the start of the row under the input.
    let body = text.trim_start_matches(['\n', '\r']);
    std::borrow::Cow::Owned(format!("\n{body}"))
}

/// An entered input as the transcript shows it: a white bar in the
/// keep-out margin on every row, a space, then the `›` (or a shell
/// command's gold `$`) and the input in bold, wrapped inside the margin.
fn input_lines(line: &str, columns: usize) -> String {
    let bar = "\x1b[1m▌\x1b[0m ";
    let (marker, text) = match line.strip_prefix('$') {
        Some(rest) => (format!("\x1b[1m{}${RESET}", gold()), rest.to_owned()),
        None => (format!("\x1b[1m›{RESET} "), line.to_owned()),
    };
    let marker_width = if line.starts_with('$') { 1 } else { 2 };
    let room = columns
        .saturating_sub(MARGIN.len() + marker_width + RIGHT_PAD)
        .max(10);
    let mut rows = Vec::new();
    // Each paragraph (Shift+Enter) starts a row of its own; the bar runs
    // down every row of the message.
    for paragraph in text.split('\n') {
        let chars: Vec<char> = paragraph.chars().collect();
        let chunks: Vec<&[char]> = if chars.is_empty() {
            vec![&[]]
        } else {
            chars.chunks(room).collect()
        };
        for chunk in chunks {
            let chunk: String = chunk.iter().collect();
            let lead = if rows.is_empty() {
                marker.clone()
            } else {
                " ".repeat(marker_width)
            };
            // Not bold: many terminals draw bold in a brighter colour
            // instead of the theme's own.
            rows.push(format!("{bar}{lead}{chunk}{RESET}\x1b[K"));
        }
    }
    if rows.is_empty() {
        rows.push(format!("{bar}{marker}\x1b[K"));
    }
    rows.push(String::new());
    rows.join("\n")
}

/// Text that starts in the margin, wrapped so every continuation row starts
/// in the margin too: nothing reaches the keep-out columns on the left.
#[cfg(test)]
fn hang(text: &str, columns: usize) -> String {
    hang_at(text, columns, MARGIN)
}

/// Tool requests, approvals and results sit one column further in than
/// replies.
const TOOL_INDENT: &str = "   ";

/// As `hang`, with continuation rows starting at `indent`.
fn hang_at(text: &str, columns: usize, indent: &str) -> String {
    let limit = columns.saturating_sub(RIGHT_PAD).max(indent.len() + 10);
    let mut out = String::with_capacity(text.len() + 16);
    let mut column = 0;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            // Escape sequences take no room.
            out.push(ch);
            if chars.peek() == Some(&'[') {
                for next in chars.by_ref() {
                    out.push(next);
                    if ('@'..='~').contains(&next) && next != '[' {
                        break;
                    }
                }
            }
            continue;
        }
        if ch == '\n' {
            out.push(ch);
            column = 0;
            continue;
        }
        if column >= limit {
            out.push('\n');
            out.push_str(indent);
            column = indent.len();
        }
        out.push(ch);
        column += 1;
    }
    out
}

/// An agent turn is starting: the model bar says so and keeps time.
pub(crate) fn turn_started(input_bytes: usize) {
    if let Ok(mut stats) = STATS.lock() {
        // The context carries over; the new input counts at once.
        let before = stats.as_ref().map_or(0, TurnStats::context_now);
        *stats = Some(TurnStats {
            started: Some(Instant::now()),
            context_tokens: before,
            unreported_bytes: input_bytes as u64,
            ..TurnStats::default()
        });
    }
    if !active() {
        return;
    }
    if let Ok(mut ended) = ENDED.lock() {
        *ended = None;
    }
    WORKING.store(true, Ordering::Relaxed);
    start_ticking();
}

/// Run the model bar's animation while a turn or a question lasts, and
/// through the dot's closing animation after it.
fn start_ticking() {
    if !TICKING.swap(true, Ordering::Relaxed) {
        std::thread::spawn(|| {
            while active()
                && (WORKING.load(Ordering::Relaxed) || ASKING.load(Ordering::Relaxed) || closing())
            {
                redraw_model_bar();
                std::thread::sleep(Duration::from_millis(crate::util::frame_ms(40, 150)));
            }
            TICKING.store(false, Ordering::Relaxed);
            if active() {
                redraw_model_bar();
            }
        });
    }
}

/// Whether the dot is still folding back after the turn ended.
fn closing() -> bool {
    ENDED
        .lock()
        .ok()
        .and_then(|ended| *ended)
        .is_some_and(|ended| ended.elapsed().as_secs_f32() < GLITCH_OUT_SECONDS + ECHO_SECONDS)
}

fn redraw_model_bar() {
    let bars = BARS
        .lock()
        .ok()
        .and_then(|bars| bars.clone())
        .unwrap_or_default();
    let _drawing = DRAWING.lock();
    let (columns, rows) = size();
    // After a resize the rows are not where they were: it is all drawn again
    // in a moment.
    if !has_room(rows) || !crate::resize::fits() {
        return;
    }
    let base = rows - extra_rows();
    let lines = model_rows(&bars, columns);
    let mut line = String::new();
    for (offset, text) in lines.iter().enumerate() {
        line.push_str(&format!(
            "\x1b[{};1H{}\x1b[K",
            base + offset,
            clip(text, columns)
        ));
    }
    // Only sent when it changed: over SSH every write crosses the network.
    if let Ok(mut last) = LAST_BAR.lock() {
        if *last == line {
            return;
        }
        last.clone_from(&line);
    }
    // The cursor is shown again only where typing goes: at the prompt, an
    // approval or a question. Through a turn or a picker it stays hidden,
    // or each frame would flash it wherever the output stopped.
    let show = cursor_back();
    write_now(&format!(
        // Overwritten in place, then the rest of the row cleared: no flicker.
        // The cursor is hidden while it visits the bar, so a slow link
        // never shows it jumping.
        "\x1b[?25l\x1b7{CUT_ROWS}{line}{WRAP_ROWS}\x1b8{show}"
    ));
    set_title();
}

/// The bottom row as last sent.
static LAST_BAR: Mutex<String> = Mutex::new(String::new());

/// A model response reported its token counts.
pub(crate) fn record_usage(usage: &xshell_core::TokenUsage) {
    if let Ok(mut stats) = STATS.lock()
        && let Some(stats) = stats.as_mut()
    {
        stats.output_tokens += usage.output;
        stats.context_tokens = usage.input + usage.cache_read + usage.cache_write + usage.output;
        stats.unreported_bytes = 0;
    }
}

/// Reply text arrived: the context grows as it streams.
pub(crate) fn record_text(bytes: usize) {
    if let Ok(mut stats) = STATS.lock()
        && let Some(stats) = stats.as_mut()
    {
        stats.unreported_bytes += bytes as u64;
    }
}

/// The agent turn ended.
pub(crate) fn turn_finished(failed: bool) {
    let from_wait = AWAITING.swap(false, Ordering::Relaxed)
        || AWAIT_END
            .lock()
            .ok()
            .and_then(|end| *end)
            .is_some_and(|end| end.elapsed() < Duration::from_millis(400));
    ENDED_WAITING.store(from_wait, Ordering::Relaxed);
    if let Ok(mut ended) = ENDED.lock() {
        *ended = Some(Instant::now());
    }
    WORKING.store(false, Ordering::Relaxed);
    unpin_recap();
    // Subagents end with their turn.
    if let Ok(mut subs) = SUBS.lock() {
        let left: u64 = subs.iter().map(Sub::tokens).sum();
        SUB_DONE_TOKENS.fetch_add(left, Ordering::Relaxed);
        subs.clear();
    }
    relayout();
    // A reply ends with its own blank line.
    SPACED.store(true, Ordering::Relaxed);
    if let Ok(mut stats) = STATS.lock()
        && let Some(stats) = stats.as_mut()
    {
        stats.elapsed = stats.started.map(|started| started.elapsed());
        stats.failed = failed;
        if let (Some(elapsed), Ok(mut session)) = (stats.elapsed, SESSION.lock()) {
            session.0 += stats.output_tokens;
            session.1 += elapsed.as_secs_f64();
        }
    }
    if active() {
        redraw_model_bar();
    }
}

/// The model in use changed (`//model`).
pub(crate) fn set_model(model: &str, window: Option<usize>) {
    if let Ok(mut bars) = BARS.lock()
        && let Some(bars) = bars.as_mut()
    {
        bars.model = model.to_owned();
        bars.window = window;
    }
}

/// The session or directory changed.
pub(crate) fn set_place(session: &str, cwd: &str) {
    if let Ok(mut bars) = BARS.lock()
        && let Some(bars) = bars.as_mut()
    {
        bars.session = session.to_owned();
        bars.cwd = cwd.to_owned();
    }
}

fn short(count: u64) -> String {
    // Windows come in thousands (128000) or powers of two (32768 is "32K",
    // not "32.8K").
    if count >= 1000 && count.is_multiple_of(1000) {
        return format!("{}K", count / 1000);
    }
    if count >= 1024 && count.is_multiple_of(1024) {
        return format!("{}K", count / 1024);
    }
    if count >= 100_000 {
        format!("{}K", count / 1000)
    } else if count >= 1000 {
        let text = format!("{:.1}", count as f64 / 1000.0);
        format!("{}K", text.trim_end_matches(".0"))
    } else {
        count.to_string()
    }
}

/// Pad or cut `text` to exactly `width` columns.
fn cell(text: &str, width: usize) -> String {
    let mut out: String = text.chars().take(width).collect();
    let length = out.chars().count();
    out.push_str(&" ".repeat(width - length));
    out
}

/// The model bar, in the design's fixed-width cells: dot, model (up to 24),
/// status (9), speed (10), time (6), then the gauge (12) and the counts
/// (12) on the right.
fn model_bar_line(bars: &Bars, columns: usize) -> String {
    let stats = STATS.lock().ok().and_then(|stats| stats.clone());
    let working = WORKING.load(Ordering::Relaxed);
    let failed = !working && stats.as_ref().is_some_and(|stats| stats.failed);
    let asking = ASKING.load(Ordering::Relaxed);
    let awaiting = (working && AWAITING.load(Ordering::Relaxed)) || asking;
    let status = if awaiting {
        "waiting"
    } else if working {
        "thinking"
    } else if failed {
        "error"
    } else {
        "ready"
    };
    let elapsed = stats.as_ref().and_then(|stats| {
        if working {
            stats.started.map(|started| started.elapsed())
        } else {
            stats.elapsed
        }
    });
    // Reply tokens per second over the whole session, the running turn
    // included as its counts arrive.
    let (mut tokens, mut seconds) = SESSION.lock().map_or((0, 0.0), |session| *session);
    if working && let Some(stats) = &stats {
        tokens += stats.output_tokens;
        seconds += stats
            .started
            .map_or(0.0, |started| started.elapsed().as_secs_f64());
    }
    let speed = if tokens > 0 && seconds >= 0.1 {
        // Fits its ten columns: no decimal from a hundred up.
        let rate = tokens as f64 / seconds;
        if rate >= 99.95 {
            format!("{rate:.0} tok/s")
        } else {
            format!("{rate:.1} tok/s")
        }
    } else {
        String::new()
    };
    let time = elapsed
        .map(|elapsed| format!("{:.1}s", elapsed.as_secs_f64()))
        .unwrap_or_default();
    let used = stats.as_ref().map_or(0, TurnStats::context_now);
    let (full, numbers) = match bars.window {
        Some(window) if window > 0 => {
            let full = if used == 0 {
                0
            } else {
                ((used as f64 / window as f64 * 12.0).round() as usize).clamp(1, 12)
            };
            (full, format!("{}/{}", short(used), short(window as u64)))
        }
        _ => (0, short(used)),
    };
    let layout = Layout::for_width(columns);
    let model = cell(&bars.model, layout.model);
    // Tokens the session's agents have written: the main model's and its
    // subagents', the running turn's as they stream.
    let written = tokens
        + SUB_DONE_TOKENS.load(Ordering::Relaxed)
        + SUBS
            .lock()
            .map_or(0, |subs| subs.iter().map(Sub::tokens).sum::<u64>());
    let written = if written > 0 {
        format!("{} tok", short(written))
    } else {
        String::new()
    };
    let gap = columns.saturating_sub(layout.left() + layout.right() + 2);
    if !styled() {
        return format!(
            "* {model}  {} {}{:>6}{}{}{numbers:>10}  {written:>9}",
            cell(status, 9),
            if layout.speed {
                format!("{} ", cell(&speed, 10))
            } else {
                String::new()
            },
            time,
            " ".repeat(gap),
            if layout.gauge {
                format!("{}{} ", "━".repeat(full), "─".repeat(12 - full))
            } else {
                String::new()
            },
        );
    }
    let since = |slot: &Mutex<Option<Instant>>| {
        slot.lock()
            .ok()
            .and_then(|at| *at)
            .map(|at| at.elapsed().as_secs_f32())
    };
    // A question has no turn to keep time: the scanner runs on its own.
    let seconds = if asking {
        since(&AWAIT_START).unwrap_or(0.0)
    } else {
        stats
            .as_ref()
            .and_then(|stats| stats.started)
            .map_or(0.0, |started| started.elapsed().as_secs_f32())
    };
    let ended = ENDED.lock().ok().and_then(|ended| *ended);
    let dot = if awaiting {
        // Into the scanner, with gold glyphs through the change.
        let waited = since(&AWAIT_START).unwrap_or(SCANNER_IN_SECONDS);
        if waited < SCANNER_IN_SECONDS {
            blend_cells(seconds, ease(waited / SCANNER_IN_SECONDS))
        } else {
            scanner_cells(seconds)
        }
    } else if working
        && let Some(after) = since(&AWAIT_END).filter(|after| *after < SCANNER_OUT_SECONDS)
    {
        // Approved: the scanner blends back into the galaxy.
        blend_cells(seconds, ease(1.0 - after / SCANNER_OUT_SECONDS))
    } else {
        dot_cells(stage(working, seconds, ended), seconds, failed)
    };
    let speed = if layout.speed {
        format!("{}{}{RESET} ", grey(), cell(&speed, 10))
    } else {
        String::new()
    };
    let mut line = format!(
        "{MARGIN}{dot}{}{}{model}{RESET}  {}{}{RESET} {speed}{}{time:>6}{RESET}",
        " ".repeat(NAME_COLUMN - MARGIN.len() - DOT_CELLS),
        white(),
        grey(),
        cell(status, 9),
        dim(),
    );
    line.push_str(&" ".repeat(gap));
    if layout.gauge {
        line.push_str(&format!(
            "{}{}{}{}{RESET} ",
            text(),
            "━".repeat(full),
            fg(58, 58, 66, 237),
            "─".repeat(12 - full),
        ));
    }
    line.push_str(&format!(
        "{}{numbers:>10}{RESET}  {}{written:>9}{RESET}",
        fg(154, 154, 154, 246),
        white(),
    ));
    line
}

/// The model bar's columns, so the subagent rows under it line up:
/// the model, then state (9), speed (10), seconds (6), and on the right
/// the context gauge (12), the context (10) and the tokens (9). A narrow
/// window drops the gauge, then the speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    model: usize,
    speed: bool,
    gauge: bool,
}

impl Layout {
    fn for_width(columns: usize) -> Self {
        let mut layout = Self {
            model: 24,
            speed: true,
            gauge: true,
        };
        for drop in 0..3 {
            match drop {
                1 => layout.gauge = false,
                2 => layout.speed = false,
                _ => {}
            }
            layout.model = 24;
            let fixed = layout.left() - layout.model + layout.right() + 3;
            let room = columns.saturating_sub(fixed);
            if room >= 14 || drop == 2 {
                layout.model = room.clamp(8, 24);
                break;
            }
        }
        layout
    }

    fn left(&self) -> usize {
        NAME_COLUMN + self.model + 2 + 9 + 1 + if self.speed { 11 } else { 0 } + 6
    }

    fn right(&self) -> usize {
        (if self.gauge { 13 } else { 0 }) + 10 + 2 + 9
    }
}

/// The model bar and, under it, a row for each running subagent (up to
/// three, then "… N more").
fn model_rows(bars: &Bars, columns: usize) -> Vec<String> {
    let mut rows = vec![model_bar_line(bars, columns)];
    let Ok(subs) = SUBS.lock() else {
        return rows;
    };
    let layout = Layout::for_width(columns);
    let gap = columns.saturating_sub(layout.left() + layout.right() + 2);
    let styled = styled();
    let now = Instant::now();
    for sub in subs.iter().take(SUBS_SHOWN) {
        // Its row is held for it, blank, until its turn in the listing.
        if now < sub.shown_at {
            rows.push(String::new());
            continue;
        }
        let model = cell(&sub.model, layout.model.saturating_sub(5));
        let state = if sub.waiting { "waiting" } else { "running" };
        let seconds = format!("{:.1}s", sub.started.elapsed().as_secs_f64());
        let tokens = match sub.tokens() {
            0 => String::new(),
            count => format!("{} tok", short(count)),
        };
        let speed = if layout.speed {
            " ".repeat(11)
        } else {
            String::new()
        };
        let right = " ".repeat(layout.right() - 9);
        if !styled {
            rows.push(format!(
                "{}↳ ## {model}  {} {speed}{seconds:>6}{}{right}{tokens:>9}",
                " ".repeat(NAME_COLUMN),
                cell(state, 9),
                " ".repeat(gap),
            ));
            continue;
        }
        let tone = if sub.waiting { gold() } else { grey() };
        rows.push(format!(
            "{}{}↳{RESET} {} {}{model}{RESET}  {tone}{}{RESET} {speed}{}{seconds:>6}{RESET}{}{right}{}{tokens:>9}{RESET}",
            " ".repeat(NAME_COLUMN),
            grey(),
            sub_square(sub.seed, sub.started.elapsed().as_secs_f32()),
            grey(),
            cell(state, 9),
            dim(),
            " ".repeat(gap),
            grey(),
        ));
    }
    // "… N more" comes last, after the rows above it.
    let more_at = subs
        .iter()
        .take(SUBS_SHOWN)
        .map(|sub| sub.shown_at)
        .max()
        .map(|at| at + STAGGER);
    if subs.len() > SUBS_SHOWN && more_at.is_some_and(|at| now < at) {
        rows.push(String::new());
    } else if subs.len() > SUBS_SHOWN {
        rows.push(format!(
            "{}{}…  {} more{RESET}",
            " ".repeat(NAME_COLUMN),
            dim(),
            subs.len() - SUBS_SHOWN
        ));
    }
    rows
}

/// A running subagent: where its row comes from.
struct Sub {
    agent: String,
    model: String,
    started: Instant,
    /// Tokens its responses reported.
    reported: u64,
    /// Text streamed since the last report, counted at four bytes a token
    /// until the report arrives.
    streamed: u64,
    /// Its square's own pattern.
    seed: u32,
    waiting: bool,
    /// When its row shows: subagents started together are listed one
    /// after another, `STAGGER` apart.
    shown_at: Instant,
}

/// How far apart the rows of subagents started together appear.
const STAGGER: Duration = Duration::from_millis(90);
/// When the last subagent row was set to appear.
static LAST_SHOWN: Mutex<Option<Instant>> = Mutex::new(None);

impl Sub {
    fn tokens(&self) -> u64 {
        self.reported + self.streamed / 4
    }
}

/// Subagent rows shown before "… N more".
const SUBS_SHOWN: usize = 3;
static SUBS: Mutex<Vec<Sub>> = Mutex::new(Vec::new());
/// Tokens written by subagents that have finished, this session.
static SUB_DONE_TOKENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Held while the bottom rows are drawn or moved, so the animation never
/// draws them where they just were.
static DRAWING: Mutex<()> = Mutex::new(());

/// Rows the subagents take under the model bar.
fn extra_rows() -> usize {
    SUBS.lock().map_or(0, |subs| rows_for(subs.len()))
}

fn rows_for(count: usize) -> usize {
    count.min(SUBS_SHOWN) + usize::from(count > SUBS_SHOWN)
}

/// A subagent started: its row appears under the model bar.
pub(crate) fn subagent_started(agent: &str, model: Option<&str>) {
    let model = model.map(str::to_owned).unwrap_or_else(|| {
        BARS.lock()
            .ok()
            .and_then(|bars| bars.as_ref().map(|bars| bars.model.clone()))
            .unwrap_or_default()
    });
    // Each square its own: the agent's name and the clock pick its pattern.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let seed = crate::splash_hash(
        agent.len() as i32 * 131 + agent.bytes().map(i32::from).sum::<i32>(),
        nanos as i32,
    );
    if let Ok(mut subs) = SUBS.lock() {
        // Its start can be reported twice (the live turn and its backlog).
        if subs.iter().any(|sub| sub.agent == agent) {
            return;
        }
        // Listed one after another: each row a little after the last.
        let now = Instant::now();
        let shown_at = LAST_SHOWN
            .lock()
            .ok()
            .map(|mut last| {
                let at = last.map_or(now, |last| (last + STAGGER).max(now));
                *last = Some(at);
                at
            })
            .unwrap_or(now);
        subs.push(Sub {
            agent: agent.to_owned(),
            model,
            started: now,
            reported: 0,
            streamed: 0,
            seed,
            waiting: false,
            shown_at,
        });
    }
    relayout();
}

/// Something a subagent did: its text and token reports count toward its
/// tokens; an approval it waits for shows as waiting.
pub(crate) fn subagent_event(agent: &str, event: &xshell_execution::ExecutionEvent) {
    use xshell_execution::ExecutionEvent;
    let Ok(mut subs) = SUBS.lock() else {
        return;
    };
    let Some(sub) = subs.iter_mut().find(|sub| sub.agent == agent) else {
        return;
    };
    match event {
        ExecutionEvent::TextDelta { text } => sub.streamed += text.len() as u64,
        ExecutionEvent::AgentResponse { usage, content, .. } => {
            sub.reported += usage
                .as_ref()
                .map_or(content.len() as u64 / 4, |usage| usage.output);
            sub.streamed = 0;
        }
        ExecutionEvent::ApprovalRequested { .. } => sub.waiting = true,
        ExecutionEvent::ToolDecision { .. } => sub.waiting = false,
        _ => {}
    }
}

/// A subagent came back: its row goes, its tokens stay in the session's.
pub(crate) fn subagent_finished(agent: &str) {
    if let Ok(mut subs) = SUBS.lock() {
        let mut done = 0;
        subs.retain(|sub| {
            let finished = sub.agent == agent;
            if finished {
                done += sub.tokens();
            }
            !finished
        });
        SUB_DONE_TOKENS.fetch_add(done, Ordering::Relaxed);
    }
    relayout();
}

/// The rows under the scroll region changed from `before` rows in all:
/// move the scroll region's foot and draw the bottom rows again. More rows
/// first scroll the transcript up out of their way (index at the region's
/// foot), so nothing written is covered; fewer rows clear the ones that
/// were bars. The cursor stays with the text it was on. Returns whether it
/// did: a new window size has everything drawn again instead.
fn relayout() -> bool {
    if !active() {
        return false;
    }
    let (columns, rows) = size();
    let after = bar_rows();
    let drawing = DRAWING.lock();
    let fit = crate::resize::fit().filter(|fit| (fit.columns, fit.rows) == (columns, rows));
    let before = fit.map_or(after, |fit| fit.bars);
    if fit.is_some() && after == before {
        return false;
    }
    // One of the two does not fit in the window, or it has a new size.
    if fit.is_none() || !has_room(rows) || rows < 8.max(3 + before) {
        drop(drawing);
        crate::resize::repaint();
        return false;
    }
    // Nothing is written to the transcript until this is.
    let _transcript = std::io::stdout().lock();
    let mut out = String::from("\x1b[?25l\x1b[0m");
    if after > before {
        let mut grow = after - before;
        let foot = rows - before;
        if let Ok(mut slack) = SLACK.lock() {
            let blank = grow.min(slack.rows);
            slack.rows -= blank;
            grow -= blank;
        }
        if grow > 0 {
            out.push_str(&format!(
                "\x1b7\x1b[{foot};1H{}\x1b8\x1b[{grow}A",
                "\x1bD".repeat(grow)
            ));
        }
        out.push_str("\x1b7");
    } else {
        out.push_str("\x1b7");
        for row in rows - before + 1..=rows {
            out.push_str(&format!("\x1b[{row};1H\x1b[2K"));
        }
    }
    out.push_str(&format!("\x1b[1;{}r", rows - after));
    out.push_str(&bars_body(columns, rows));
    out.push_str("\x1b8");
    out.push_str(cursor_back());
    write_now(&out);
    crate::resize::drawn(columns, rows);
    forget_last_bar();
    true
}

/// A subagent's square: two cells of half blocks, four square pixels, each
/// drifting through the fire colours on its own clock. `seed` makes every
/// subagent's pattern and pace its own.
fn sub_square(seed: u32, seconds: f32) -> String {
    const FIRE: [[f32; 3]; 5] = [
        [255.0, 122.0, 12.0],
        [236.0, 42.0, 30.0],
        [255.0, 175.0, 0.0],
        [150.0, 20.0, 30.0],
        [255.0, 80.0, 20.0],
    ];
    let pixel = |index: u32| -> [f32; 3] {
        let pace = 0.6 + (crate::splash_hash(seed as i32, index as i32 + 7) % 100) as f32 / 100.0;
        let x =
            seconds * pace + (crate::splash_hash(seed as i32, index as i32) % 1000) as f32 / 100.0;
        let step = x.floor();
        let t = x - step;
        let t = t * t * (3.0 - 2.0 * t);
        let pick = |k: f32| {
            FIRE[crate::splash_hash(seed as i32 ^ index as i32, k as i32) as usize % FIRE.len()]
        };
        let (a, b) = (pick(step), pick(step + 1.0));
        [
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
        ]
    };
    format!(
        "{}{}",
        pixel_cell(Some(pixel(0)), Some(pixel(2)), 1.0),
        pixel_cell(Some(pixel(1)), Some(pixel(3)), 1.0)
    )
}

/// The column where the model name starts: the margin, "xshell" and three
/// spaces.
const NAME_COLUMN: usize = 2 + 6 + 3;

/// Cells "xshell" takes on the bottom row, which the galaxy takes over
/// while the model works; each is two half-block pixels.
const DOT_CELLS: usize = 6;
/// Seconds for "xshell" to glitch into the galaxy.
const GLITCH_IN_SECONDS: f32 = 0.6;
/// How often the glitch glyphs change, per second.
const GLYPH_RATE: f32 = 9.0;
/// The ending: the galaxy glitches back into "xshell", 800 ms in all.
const GLITCH_OUT_SECONDS: f32 = 0.8;
/// Then a gold echo of glyphs over the letters, fading quickly.
const ECHO_SECONDS: f32 = 0.45;
/// Single-width glyphs for the glitch.
const GLYPHS: &[char] = &[
    'ｦ', 'ｱ', 'ｲ', 'ｳ', 'ｴ', 'ｵ', 'ｶ', 'ｷ', 'ｸ', 'ｹ', 'ｺ', 'ｻ', 'ｼ', 'ｽ', 'ｾ', 'ｿ', 'ﾀ', 'ﾁ', 'ﾂ',
    'ﾃ', 'ﾄ', 'ﾅ', 'ﾆ', 'ﾇ', 'ﾈ', 'ﾉ', 'ﾊ', 'ﾋ', 'ﾌ', 'ﾍ', 'ﾎ', 'ﾏ', 'ﾐ', 'ﾑ', 'ﾒ', 'ﾓ', 'ﾔ', 'ﾕ',
    'ﾖ', 'ﾗ', 'ﾘ', 'ﾙ', 'ﾚ', 'ﾛ', 'ﾜ', 'ﾝ',
];

/// Where the bottom row's animation is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    /// "xshell", in the gradient (white after a failed turn).
    Ready,
    /// Glitching between "xshell" (0) and the galaxy (1).
    Glitch(f32),
    /// The galaxy, turning.
    Thinking,
    /// After the turn, back at "xshell": a gold echo of glyphs fading, 0 to 1.
    Echo(f32),
}

pub(crate) fn ease(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// The stage for a turn `seconds` old, or one that `ended` a while ago:
/// "xshell" glitches into the galaxy, the galaxy turns, then glitches back.
fn stage(working: bool, seconds: f32, ended: Option<Instant>) -> Stage {
    if working {
        if seconds < GLITCH_IN_SECONDS {
            return Stage::Glitch(ease(seconds / GLITCH_IN_SECONDS));
        }
        return Stage::Thinking;
    }
    let Some(ended) = ended else {
        return Stage::Ready;
    };
    let after = ended.elapsed().as_secs_f32();
    if after < GLITCH_OUT_SECONDS {
        return Stage::Glitch(ease(1.0 - after / GLITCH_OUT_SECONDS));
    }
    let echo = after - GLITCH_OUT_SECONDS;
    if echo < ECHO_SECONDS {
        return Stage::Echo(echo / ECHO_SECONDS);
    }
    Stage::Ready
}

/// One letter of "xshell": the gradient, or white when the model failed.
fn letter(index: usize, failed: bool) -> String {
    let ch = "xshell".chars().nth(index).unwrap_or(' ');
    if failed {
        return format!("{}{ch}{RESET}", white());
    }
    // The red gradient: a touch orange at the x, a touch crimson at the l.
    let colour = crate::splash::red_gradient(index, DOT_CELLS);
    format!(
        "\x1b[1m{}{ch}{RESET}",
        fg(colour.0, colour.1, colour.2, crate::splash::to_256(colour))
    )
}

/// A glitch glyph in the galaxy's gold.
fn glitch_glyph(cell: usize, frame: i32, brightness: f32) -> String {
    let glyph = GLYPHS[crate::splash_hash(cell as i32 * 31, frame) as usize % GLYPHS.len()];
    let tint = [255.0, 175.0, 0.0].map(|channel: f32| channel * brightness);
    format!("{}{glyph}{RESET}", rgb_fg(to_rgb(tint)))
}

/// The bottom row's first `DOT_CELLS` cells at `stage`.
fn dot_cells(stage: Stage, seconds: f32, failed: bool) -> String {
    let frame = (seconds * GLYPH_RATE) as i32;
    let cells: Vec<String> = match stage {
        Stage::Ready => (0..DOT_CELLS).map(|cell| letter(cell, failed)).collect(),
        Stage::Glitch(amount) => {
            // Each cell flips between its letter, a glyph and the galaxy,
            // more of them galaxy as `amount` grows; glyphs show most in
            // the middle of the change.
            let pixels = thinking_pixels(seconds);
            // A turn cancelled at an approval glitches back from the scanner.
            let from_scanner = ENDED_WAITING.load(Ordering::Relaxed);
            let bar = scanner(seconds);
            let glyphs = 0.35 * (1.0 - (2.0 * amount - 1.0).abs());
            (0..DOT_CELLS)
                .map(|cell| {
                    let roll =
                        (crate::splash_hash(cell as i32 * 7 + 1, frame) % 1000) as f32 / 1000.0;
                    if roll < amount * 0.95 && from_scanner {
                        format!("{} {RESET}", rgb_bg(bar[cell]))
                    } else if roll < amount * 0.95 {
                        pixel_cell(pixels[0][cell], pixels[1][cell], 1.0)
                    } else if roll < amount * 0.95 + glyphs {
                        glitch_glyph(cell, frame, 0.7)
                    } else {
                        letter(cell, failed)
                    }
                })
                .collect()
        }
        Stage::Thinking => vec![thinking_cells(seconds)],
        Stage::Echo(progress) => {
            // A few gold glyphs over the letters, fading fast.
            let fade = (1.0 - progress).powi(2);
            (0..DOT_CELLS)
                .map(|cell| {
                    let roll = crate::splash_hash(cell as i32 * 13 + 7, (progress * 6.0) as i32);
                    if (roll % 100) as f32 / 100.0 < 0.5 * fade {
                        let glyph = GLYPHS[roll as usize % GLYPHS.len()];
                        let gold = [255.0, 175.0, 0.0].map(|channel: f32| channel * fade.max(0.3));
                        format!("{}{glyph}{RESET}", rgb_fg(to_rgb(gold)))
                    } else {
                        letter(cell, failed)
                    }
                })
                .collect()
        }
    };
    cells.concat()
}

/// Seconds for the galaxy to blend into the scanner, and back.
const SCANNER_IN_SECONDS: f32 = 0.7;
const SCANNER_OUT_SECONDS: f32 = 0.9;
/// The scanner's grey and its seconds for one sweep there and back.
const SCANNER_GREY: [f32; 3] = [44.0, 44.0, 50.0];
const SCANNER_PERIOD: f32 = 2.4;
/// The empty sky behind the galaxy's pixels.
const SKY: [f32; 3] = [11.0, 11.0, 14.0];

/// While an approval waits: a grey bar with a gold glow sweeping back and
/// forth, easing at the ends, one colour per cell, blended every frame.
fn scanner(seconds: f32) -> [(u8, u8, u8); DOT_CELLS] {
    let swing = 0.5 - 0.5 * (std::f32::consts::TAU * seconds / SCANNER_PERIOD).cos();
    let centre = swing * (DOT_CELLS - 1) as f32;
    let mut cells = [(0, 0, 0); DOT_CELLS];
    for (cell, colour) in cells.iter_mut().enumerate() {
        let glow = (-((cell as f32 - centre) / 0.9).powi(2)).exp();
        *colour = to_rgb(super_lerp(SCANNER_GREY, [255.0, 175.0, 0.0], glow));
    }
    cells
}

fn scanner_cells(seconds: f32) -> String {
    scanner(seconds)
        .iter()
        .map(|colour| format!("{} {RESET}", rgb_bg(*colour)))
        .collect()
}

/// The galaxy blended `toward` the scanner (0 galaxy, 1 scanner), with a
/// few gold glyphs flickering through the middle of the change.
fn blend_cells(seconds: f32, toward: f32) -> String {
    let pixels = thinking_pixels(seconds);
    let bar = scanner(seconds);
    let frame = (seconds * GLYPH_RATE) as i32;
    let glyphs = 0.3 * (1.0 - (2.0 * toward - 1.0).abs());
    (0..DOT_CELLS)
        .map(|cell| {
            let roll = (crate::splash_hash(cell as i32 * 11 + 5, frame) % 1000) as f32 / 1000.0;
            if roll < glyphs {
                return glitch_glyph(cell, frame, 0.85);
            }
            let target = [bar[cell].0, bar[cell].1, bar[cell].2].map(f32::from);
            let mix =
                |pixel: Option<[f32; 3]>| Some(super_lerp(pixel.unwrap_or(SKY), target, toward));
            pixel_cell(mix(pixels[0][cell]), mix(pixels[1][cell]), 1.0)
        })
        .collect()
}

pub(crate) fn to_rgb(colour: [f32; 3]) -> (u8, u8, u8) {
    let colour = over_background(colour);
    let to = |channel: f32| channel.round().clamp(0.0, 255.0) as u8;
    (to(colour[0]), to(colour[1]), to(colour[2]))
}

/// The terminal's own background, when the welcome screen learnt it (OSC 11)
/// and xshell is not painting its own.
static TERMINAL_BACKGROUND: Mutex<Option<[f32; 3]>> = Mutex::new(None);

/// Remember the terminal's background, so the animations fade into it.
pub(crate) fn set_terminal_background(colour: [u8; 3]) {
    if let Ok(mut background) = TERMINAL_BACKGROUND.lock() {
        *background = Some(colour.map(f32::from));
    }
}

/// A pixel of the animations, made to look see-through over the terminal's
/// own background. They are drawn as if on black, darker meaning fainter;
/// here a pixel takes on the background as much as it is dark, so a faint
/// one fades into a warm or light theme instead of showing as a dark
/// square, and a bright one stays as it is. Unchanged when the background
/// is not known.
pub(crate) fn over_background(colour: [f32; 3]) -> [f32; 3] {
    match TERMINAL_BACKGROUND.lock().ok().and_then(|bg| *bg) {
        Some(background) => blend_over(colour, background),
        None => colour,
    }
}

/// `colour`, drawn as if on black, over `background`: as much of the
/// background shows through as the colour is dark.
fn blend_over(colour: [f32; 3], background: [f32; 3]) -> [f32; 3] {
    let strength = (colour.iter().copied().fold(0.0, f32::max) / 255.0).clamp(0.0, 1.0);
    [0, 1, 2].map(|at| (colour[at] + background[at] * (1.0 - strength)).min(255.0))
}

/// One cell of two half-block pixels, dimmed by `fade`.
fn pixel_cell(top: Option<[f32; 3]>, bottom: Option<[f32; 3]>, fade: f32) -> String {
    let dim = |pixel: Option<[f32; 3]>| pixel.map(|colour| to_rgb(colour.map(|c| c * fade)));
    match (dim(top), dim(bottom)) {
        (Some(top), Some(bottom)) => format!("{}{}▀{RESET}", rgb_fg(top), rgb_bg(bottom)),
        (Some(top), None) => format!("{}▀{RESET}", rgb_fg(top)),
        (None, Some(bottom)) => format!("{}▄{RESET}", rgb_fg(bottom)),
        (None, None) => " ".to_owned(),
    }
}

/// Smooth value noise in -1..1 along `x`, one stream per `seed`.
fn noise(x: f32, seed: i32) -> f32 {
    let cell = x.floor();
    let f = x - cell;
    let value = |at: f32| (crate::splash_hash(at as i32, seed) % 2000) as f32 / 1000.0 - 1.0;
    let (a, b) = (value(cell), value(cell + 1.0));
    a + (b - a) * (f * f * (3.0 - 2.0 * f))
}

/// The thinking colours, looped: xshell's red, a brighter red, a deep red,
/// orange, gold.
fn flow_colour(t: f32) -> [f32; 3] {
    const STOPS: [[f32; 3]; 6] = [
        [225.0, 15.0, 50.0],
        [255.0, 0.0, 60.0],
        [180.0, 10.0, 40.0],
        [255.0, 135.0, 0.0],
        [255.0, 175.0, 0.0],
        [225.0, 15.0, 50.0],
    ];
    let t = t.rem_euclid(1.0) * (STOPS.len() - 1) as f32;
    let index = (t as usize).min(STOPS.len() - 2);
    super_lerp(STOPS[index], STOPS[index + 1], t - index as f32)
}

/// The thinking box's pixels: a gradient flowing along the box at a speed
/// that wanders and sometimes reverses, with purple pixels fading in and
/// out at random. Two pixels high and `DOT_CELLS` wide.
fn flow_pixels(seconds: f32) -> BoxPixels {
    const PURPLE: [f32; 3] = [150.0, 60.0, 225.0];
    const DEEP_PURPLE: [f32; 3] = [95.0, 30.0, 160.0];
    // The flow's position: steady drift plus a slow random wander, so its
    // speed changes and now and then it runs backwards.
    let phase = 0.1 * seconds + 0.75 * noise(seconds * 0.4, 11);
    let purple = super_lerp(PURPLE, DEEP_PURPLE, 0.5 + 0.5 * noise(seconds, 56));
    let mut pixels = [[SKY; DOT_CELLS]; 2];
    for (row, line) in pixels.iter_mut().enumerate() {
        for (cell, pixel) in line.iter_mut().enumerate() {
            let base = flow_colour(cell as f32 * 0.09 + row as f32 * 0.04 - phase);
            let k = (noise(seconds * 0.7 + cell as f32 * 3.1 + row as f32 * 7.7, 55) * 1.6 - 0.6)
                .clamp(0.0, 1.0);
            *pixel = super_lerp(base, purple, k);
        }
    }
    pixels
}

/// How fast the galaxy turns.
const GALAXY_SPEED: f32 = 1.4;
/// Seconds for the galaxy and the flow to fade into each other and back.
const MERGE_PERIOD: f32 = 7.0;

/// The galaxy: a small tilted two-armed spiral, two pixels high and
/// `DOT_CELLS` wide, each star in its own colour. A pixel's brightness
/// follows the light falling on it, so stars fade in and out of cells
/// rather than switching.
fn galaxy_soft(seconds: f32) -> BoxPixels {
    const COLUMNS: usize = DOT_CELLS;
    const ROWS: usize = 2;
    // The design's stars.
    let mut seed: u32 = 0x0d07;
    let mut next = || {
        seed = seed.wrapping_add(0x6D2B_79F5);
        let mut t = seed;
        t = (t ^ (t >> 15)).wrapping_mul(1 | t);
        t = (t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t))) ^ t;
        (t ^ (t >> 14)) as f32 / 4_294_967_296.0
    };
    let (tilt_sin, tilt_cos) = (-0.42f32).sin_cos();
    let mut light = [0.0f32; COLUMNS * ROWS];
    let mut colour = [[0.0f32; 3]; COLUMNS * ROWS];
    let mut add = |column: f32, row: f32, level: f32, rgb: [f32; 3]| {
        if (0.0..COLUMNS as f32).contains(&column) && (0.0..ROWS as f32).contains(&row) {
            let at = row as usize * COLUMNS + column as usize;
            light[at] += level;
            for (sum, channel) in colour[at].iter_mut().zip(rgb) {
                *sum += channel * level;
            }
        }
    };
    let centre = (COLUMNS as f32 / 2.0, ROWS as f32 / 2.0);
    // The core, a little paler than the red.
    add(
        centre.0 - 0.5,
        centre.1 - 0.5,
        1.0,
        super_lerp([225.0, 15.0, 50.0], [255.0, 210.0, 220.0], 0.4),
    );
    let angle = seconds * GALAXY_SPEED;
    for i in 0..46i32 {
        let r = 0.15 + next().powf(0.9) * 0.85;
        let theta = (i % 2) as f32 * std::f32::consts::PI + r * 4.6 + (next() - 0.5) * 0.7;
        let hue = next();
        let a = theta + angle * (1.0 + 0.2 * (1.0 - r));
        let (x, y) = (r * a.cos(), r * a.sin() * 0.6);
        let (x, y) = (x * tilt_cos - y * tilt_sin, x * tilt_sin + y * tilt_cos);
        add(
            centre.0 + x * (COLUMNS as f32 / 2.0),
            centre.1 + y * (ROWS as f32 / 2.0) * 1.2,
            0.5 + 0.5 * (1.0 - r),
            flow_colour(hue * 0.6 + seconds / 24.0),
        );
    }
    let mut pixels = [[SKY; DOT_CELLS]; 2];
    for (row, line) in pixels.iter_mut().enumerate() {
        for (column, pixel) in line.iter_mut().enumerate() {
            let at = row * COLUMNS + column;
            if light[at] > 0.0 {
                let star = colour[at].map(|channel| channel / light[at]);
                *pixel = super_lerp(SKY, star, (light[at] / 0.7).min(1.0));
            }
        }
    }
    pixels
}

/// The thinking box's pixels: the galaxy and the purple-flecked flow,
/// fading into each other and back every `MERGE_PERIOD` seconds.
fn thinking_pixels(seconds: f32) -> [[Option<[f32; 3]>; DOT_CELLS]; 2] {
    let galaxy = galaxy_soft(seconds);
    let flow = flow_pixels(seconds);
    let k = 0.5 + 0.5 * (std::f32::consts::TAU * seconds / MERGE_PERIOD).sin();
    let mut pixels = [[None; DOT_CELLS]; 2];
    for (row, line) in pixels.iter_mut().enumerate() {
        for (cell, pixel) in line.iter_mut().enumerate() {
            *pixel = Some(super_lerp(galaxy[row][cell], flow[row][cell], k));
        }
    }
    pixels
}

/// The thinking box as last drawn, and when: each frame eases toward the
/// next, so pixels fade on and off instead of switching.
static EASED: Mutex<Option<(f32, BoxPixels)>> = Mutex::new(None);

/// Two rows of `DOT_CELLS` pixel colours.
type BoxPixels = [[[f32; 3]; DOT_CELLS]; 2];

fn eased_pixels(seconds: f32) -> BoxPixels {
    let target = thinking_pixels(seconds).map(|line| line.map(|pixel| pixel.unwrap_or(SKY)));
    let Ok(mut eased) = EASED.lock() else {
        return target;
    };
    let shown = match *eased {
        Some((then, previous)) if (0.0..1.0).contains(&(seconds - then)) => {
            // About a tenth of a second to settle, whatever the frame rate.
            let step = 1.0 - (-(seconds - then) / 0.12).exp();
            let mut shown = previous;
            for (row, line) in shown.iter_mut().enumerate() {
                for (cell, pixel) in line.iter_mut().enumerate() {
                    *pixel = super_lerp(*pixel, target[row][cell], step);
                }
            }
            shown
        }
        _ => target,
    };
    *eased = Some((seconds, shown));
    shown
}

/// The thinking box: the galaxy and the flow fading into each other, with
/// now and then a gold glyph glowing up over a cell and fading back.
fn thinking_cells(seconds: f32) -> String {
    let pixels = eased_pixels(seconds);
    (0..DOT_CELLS)
        .map(|cell| {
            let (top, bottom) = (pixels[0][cell], pixels[1][cell]);
            let sparkle =
                (noise(seconds * 1.6 + cell as f32 * 5.3, 77) * 2.2 - 1.5).clamp(0.0, 1.0);
            if sparkle <= 0.05 {
                return pixel_cell(Some(top), Some(bottom), 1.0);
            }
            let glyph = GLYPHS[crate::splash_hash(cell as i32 * 31, (seconds * 4.0) as i32)
                as usize
                % GLYPHS.len()];
            let shine = super_lerp(top, [255.0, 175.0, 0.0], sparkle);
            format!(
                "{}{}{glyph}{RESET}",
                rgb_fg(to_rgb(shine)),
                rgb_bg(to_rgb(bottom))
            )
        })
        .collect()
}

/// Any colour as a foreground, 24-bit or the nearest 256-colour entry.
pub(crate) fn rgb_fg((r, g, b): (u8, u8, u8)) -> String {
    fg(r, g, b, crate::splash::to_256(crate::splash::Rgb(r, g, b)))
}

/// Any colour as a background.
fn rgb_bg((r, g, b): (u8, u8, u8)) -> String {
    if truecolor() {
        format!("\x1b[48;2;{r};{g};{b}m")
    } else {
        format!(
            "\x1b[48;5;{}m",
            crate::splash::to_256(crate::splash::Rgb(r, g, b))
        )
    }
}

pub(crate) fn super_lerp(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// The tool request line, as the design shows it: dim, with a shell
/// command's `$` in gold.
pub(crate) fn tool_request(tag: &str, summary: &str) -> String {
    if !active() {
        return format!("{tag}agent requests: {summary}");
    }
    let summary = match summary.strip_prefix("$ ") {
        Some(command) => format!("{}$ {RESET}{}{command}", tool_gold(), grey()),
        None => format!("{}{summary}", grey()),
    };
    hang_at(
        &format!(
            "{TOOL_INDENT}{}{tag}agent requests: {RESET}{summary}{RESET}",
            grey()
        ),
        size().0,
        TOOL_INDENT,
    )
}

/// An approval prompt: in the transcript's margin, with "Approve" and the
/// answers in the same gold as the shell's `$`.
pub(crate) fn approval_prompt(summary: &str, why: &str, answers: &str) -> String {
    if !active() {
        return format!("Approve `{summary}`{why}? {answers} ");
    }
    let columns = size().0;
    // The model waits for the answer; the bar says so.
    if !AWAITING.swap(true, Ordering::Relaxed)
        && let Ok(mut start) = AWAIT_START.lock()
    {
        *start = Some(Instant::now());
    }
    // The input rows' `›` turns gold with it.
    crate::glow::turn(crate::glow::Tone::Person);
    recolour_live();
    // A blank row between the request and the question.
    let mut prompt = String::from("\n");
    prompt += &hang_at(
        &format!(
            "{TOOL_INDENT}\x1b[1m{}Approve{RESET} `{summary}`{why}? \x1b[1m{}{answers} ›{RESET} ",
            gold(),
            gold()
        ),
        columns,
        TOOL_INDENT,
    );
    // Leave room on the last row for the answer, so it is typed inside the
    // margin rather than wrapping to the far left.
    let last_row: usize = prompt.rsplit('\n').next().map_or(0, visible_width);
    if last_row + 4 > columns {
        prompt.push('\n');
        prompt.push_str(TOOL_INDENT);
    }
    prompt
}

/// `text` cut to fit `columns`, short of the last column so a bar never
/// wraps (or scrolls the screen from its bottom row).
fn clip(text: &str, columns: usize) -> String {
    let limit = columns.saturating_sub(1);
    let mut out = String::with_capacity(text.len());
    let mut width = 0;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            out.push(ch);
            for next in chars.by_ref() {
                out.push(next);
                if ('@'..='~').contains(&next) && next != '[' {
                    break;
                }
            }
            continue;
        }
        if width >= limit {
            continue;
        }
        out.push(ch);
        width += 1;
    }
    out.push_str(RESET);
    out
}

/// Columns `text` takes, escape sequences aside.
pub(crate) fn visible_width(text: &str) -> usize {
    let mut width = 0;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) && next != '[' {
                    break;
                }
            }
            continue;
        }
        width += 1;
    }
    width
}

/// A note from xshell itself, in the margin and grey. The line is cleared
/// first, so a `^C` the terminal echoed there goes.
pub(crate) fn notice(text: &str) {
    if active() {
        write_transcript(&after_input(&format!(
            "\r\x1b[K{TOOL_INDENT}{}{text}{RESET}\n",
            grey()
        )));
    } else {
        std::eprintln!("\r\nxshell: {text}");
    }
}

/// Asks whether a mistyped `//command` meant `suggested`: in the margin,
/// the suggestion in gold like the other things waiting on the person.
pub(crate) fn suggestion(typed: &str, suggested: &str) -> String {
    if !styled() {
        return format!("xshell: no command {typed} · did you mean {suggested}?  ⏎ yes  esc no ");
    }
    let indent = if active() { TOOL_INDENT } else { "" };
    format!(
        "\r\x1b[K{indent}{grey}no command {typed} · did you mean {gold}{suggested}{grey}?   \
         {white}⏎{grey} yes   {white}esc{grey} no  \x1b[1m{gold}›{RESET} ",
        grey = grey(),
        gold = gold(),
        white = white(),
    )
}

/// xshell waits on the person (a question, a list to choose from): the
/// bottom row runs the gold scanner, and glitches back into the logo after.
pub(crate) fn waiting(on: bool) {
    if !active() {
        return;
    }
    if on {
        crate::glow::turn(crate::glow::Tone::Person);
        if let Ok(mut start) = AWAIT_START.lock() {
            *start = Some(Instant::now());
        }
        ASKING.store(true, Ordering::Relaxed);
        if let Ok(mut ended) = ENDED.lock() {
            *ended = None;
        }
    } else {
        ASKING.store(false, Ordering::Relaxed);
        ENDED_WAITING.store(true, Ordering::Relaxed);
        if let Ok(mut end) = AWAIT_END.lock() {
            *end = Some(Instant::now());
        }
        if let Ok(mut ended) = ENDED.lock() {
            *ended = Some(Instant::now());
        }
    }
    start_ticking();
}

/// Ask the person for a line of text: the question in gold over a gold
/// `›`, while the bottom row runs the waiting scanner. None for esc, or
/// when nothing could be read.
pub(crate) fn ask(question: &str, hint: &str) -> Option<String> {
    let styled = active();
    if styled {
        waiting(true);
        write_now(&format!(
            "\r\x1b[K{TOOL_INDENT}{}{question}{}  {hint}{RESET}\n{TOOL_INDENT}\x1b[1m{}›{RESET} ",
            gold(),
            grey(),
            gold()
        ));
    } else {
        print!("{question} ({hint}) › ");
        let _ = std::io::stdout().flush();
    }
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    if styled {
        waiting(false);
    }
    match read {
        Ok(0) | Err(_) => None,
        Ok(_) if line.contains('\x1b') => None,
        Ok(_) => Some(line.trim().to_owned()),
    }
}

/// A turn ended in an error (a cancelled turn included).
pub(crate) fn agent_error(text: &str) {
    if active() {
        write_transcript(&after_input(&format!(
            "{TOOL_INDENT}{}{text}{RESET}\n",
            grey()
        )));
    } else {
        std::eprintln!("xshell agent error: {text}");
    }
}

/// An approval was answered: two blank rows under it.
pub(crate) fn after_approval() {
    if AWAITING.swap(false, Ordering::Relaxed)
        && let Ok(mut end) = AWAIT_END.lock()
    {
        *end = Some(Instant::now());
    }
    if active() {
        crate::glow::turn(crate::glow::Tone::Model);
        if let Some(view) = LIVE.lock().ok().and_then(|live| live.clone()) {
            crate::glow::typing(&view.line);
        }
        recolour_live();
        write_transcript("\n\n");
    }
}

/// A tool result, as the design shows it: a dim label and grey output.
pub(crate) fn tool_result(formatted: &str) -> String {
    if !active() {
        return formatted.to_owned();
    }
    let mut out = String::new();
    // One grey for the label and the output.
    for line in formatted.lines() {
        let colour = grey();
        out.push_str(&hang_at(
            &format!("{TOOL_INDENT}{colour}{line}{RESET}\n"),
            size().0,
            TOOL_INDENT,
        ));
    }
    out
}

/// Standard output for an agent's reply, set in by the margin while the
/// frame is drawn.
pub(crate) struct Out {
    inner: std::io::Stdout,
}

/// Whether the reply's output is at the start of a line, across writers.
static AT_LINE_START: AtomicBool = AtomicBool::new(true);
/// An escape sequence the renderer has begun but not finished writing:
/// `write!` sends `\x1b[`, the codes and the `m` in separate writes.
static PENDING: Mutex<Vec<u8>> = Mutex::new(Vec::new());

impl Out {
    pub(crate) fn new() -> Self {
        Self {
            inner: std::io::stdout(),
        }
    }
}

impl Write for Out {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if !active() {
            return self.inner.write(buffer);
        }
        let mut input = PENDING
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default();
        match std::str::from_utf8(buffer) {
            Ok(text) => input.extend_from_slice(after_input(text).as_bytes()),
            Err(_) => input.extend_from_slice(buffer),
        }
        let mut at_line_start = AT_LINE_START.load(Ordering::Relaxed);
        let (out, pending) = shape_reply(&input, &mut at_line_start);
        AT_LINE_START.store(at_line_start, Ordering::Relaxed);
        if let Ok(mut held) = PENDING.lock() {
            *held = pending;
        }
        let mut inner = crate::resize::transcript();
        if let Ok(mut slack) = SLACK.lock() {
            slack.spend(&String::from_utf8_lossy(&out), size().0);
        }
        inner.write_all(&out)?;
        inner.flush()?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A reply as the frame shows it: each line set in by the margin and
/// faint, the renderer's colours removed. Returns what to write and any
/// unfinished escape sequence to hold for the next write.
fn shape_reply(input: &[u8], at_line_start: &mut bool) -> (Vec<u8>, Vec<u8>) {
    let mut out = Vec::with_capacity(input.len() + 16);
    let mut index = 0;
    while index < input.len() {
        let byte = input[index];
        // The margin comes first on a line, before any styling.
        if *at_line_start && byte != b'\n' {
            out.extend_from_slice(MARGIN.as_bytes());
            out.extend_from_slice(FAINT.as_bytes());
            *at_line_start = false;
        }
        if byte == 0x1b {
            let rest = &input[index..];
            let finished = rest.len() >= 2
                && (rest[1] != b'[' || rest[2..].iter().any(|byte| (0x40..=0x7e).contains(byte)));
            if !finished {
                return (out, rest.to_vec());
            }
            if rest[1] == b'[' {
                let end = 2 + rest[2..]
                    .iter()
                    .position(|byte| (0x40..=0x7e).contains(byte))
                    .unwrap_or(0);
                if rest[end] == b'm' {
                    let parameters = String::from_utf8_lossy(&rest[2..end]);
                    out.extend_from_slice(uncoloured_sgr(&parameters).as_bytes());
                } else {
                    out.extend_from_slice(&rest[..=end]);
                }
                index += end + 1;
                continue;
            }
        }
        out.push(byte);
        if byte == b'\n' {
            *at_line_start = true;
        }
        index += 1;
    }
    (out, Vec::new())
}

/// Replies: plain text in the terminal's own colour, easy to read.
const FAINT: &str = "\x1b[0m";

/// An SGR sequence with its colours removed, and a reset kept faint.
fn uncoloured_sgr(parameters: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut parts = parameters.split(';').peekable();
    let mut reset = parameters.is_empty();
    while let Some(part) = parts.next() {
        match part {
            "" | "0" => reset = true,
            "38" | "48" | "58" => {
                // An extended colour: 5;n or 2;r;g;b.
                match parts.next() {
                    Some("5") => {
                        parts.next();
                    }
                    Some("2") => {
                        parts.next();
                        parts.next();
                        parts.next();
                    }
                    _ => {}
                }
            }
            "39" | "49" => {}
            colour
                if colour.parse::<u16>().is_ok_and(|code| {
                    (30..=37).contains(&code)
                        || (40..=47).contains(&code)
                        || (90..=97).contains(&code)
                        || (100..=107).contains(&code)
                }) => {}
            // Normal intensity would undo the faint text.
            "22" => {
                reset = true;
            }
            other => kept.push(other),
        }
    }
    let mut out = String::new();
    if reset {
        out.push_str(FAINT);
    }
    if !kept.is_empty() {
        out.push_str(&format!("\x1b[{}m", kept.join(";")));
    }
    out
}

/// The line being typed, as the editor shows it: a leading `$` in gold.
/// The text stays exactly where the editor puts it (each character in its
/// own column), so the cursor sits right after it; the transcript line
/// shows the gold `$` in place of the `›` once the input is entered.
pub(crate) fn highlight_input(line: &str) -> Option<String> {
    if !active() {
        return None;
    }
    let rest = line.strip_prefix('$')?;
    Some(format!("\x1b[1m{}${RESET}{rest}", gold()))
}

/// The input line as the editor draws it: `prompt`, then `line`.
pub(crate) fn painted_input(prompt: &str, line: &str) -> String {
    let prompt = highlight_prompt(prompt).unwrap_or_else(|| prompt.to_owned());
    prompt + &highlight_input(line).unwrap_or_else(|| line.to_owned())
}

/// The line being typed is drawn after `prompt`: say where that leaves the
/// `›`, so it can glow while the editor waits. Searching the history shows
/// another prompt, without one.
pub(crate) fn input_drawn(prompt: &str, line: &str, pos: usize) {
    if active() && styled() && prompt.starts_with(PROMPT) {
        crate::glow::typing(line);
        crate::glow::mark_line(PROMPT.chars().count(), MARGIN.len(), line, pos);
    } else {
        crate::glow::unmark();
    }
}

/// The prompt as the editor shows it: the current input's `›` in the glow's
/// colour now.
pub(crate) fn highlight_prompt(prompt: &str) -> Option<String> {
    if !styled() {
        return None;
    }
    let rest = prompt.strip_prefix(PROMPT)?;
    // The white bar that marks inputs shows while typing too, so nothing
    // moves when the input is entered.
    Some(format!(
        "\x1b[1m▌{RESET} \x1b[1m{}›{RESET} {rest}",
        crate::glow::colour()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recap_row_fits_between_the_margins() {
        let strip = |text: &str| -> String {
            let mut out = String::new();
            let mut escape = false;
            for ch in text.chars() {
                match (escape, ch) {
                    (false, '\x1b') => escape = true,
                    (true, ch) if ch.is_ascii_alphabetic() => escape = false,
                    (true, _) => {}
                    (false, ch) => out.push(ch),
                }
            }
            out
        };
        let line = strip(&recap_line(
            "Designing the xshell recap",
            "We're working in this session to build the idle recap feature of xshell.",
            60,
        ));
        assert_eq!(line.chars().count(), 58, "{line}");
        // Styled, the margin holds a grey bar; plain, it stays blank.
        let body = line.trim_start_matches(['▌', ' ']);
        assert!(
            body.starts_with("Recap: Designing the xshell recap. We're"),
            "{line}"
        );
        assert!(line.ends_with('…'), "{line}");
    }

    #[test]
    fn faint_pixels_take_on_the_terminal_background() {
        let warm = [58.0, 46.0, 38.0];
        // Black is the background itself; a bright pixel stays bright.
        assert_eq!(blend_over([0.0; 3], warm), warm);
        assert_eq!(blend_over([255.0, 175.0, 0.0], warm), [255.0, 175.0, 0.0]);
        // A faint one is lifted toward the background, not left dark.
        let faint = blend_over([30.0, 10.0, 5.0], warm);
        assert!(
            faint.iter().zip(warm).all(|(f, w)| *f >= w * 0.8),
            "{faint:?}"
        );
    }

    #[test]
    fn every_print_keeps_the_margin_across_calls() {
        let mut at_start = true;
        // A tag printed on its own, then the rest of its line.
        let first = margined("[delegate-3]", &mut at_start);
        let second = margined(" tool result:\n", &mut at_start);
        assert_eq!(format!("{first}{second}"), "  [delegate-3] tool result:\n");
        // Colour codes first: the margin goes before what is shown.
        assert_eq!(
            margined("\x1b[1mbold\x1b[0m\n", &mut at_start),
            "\x1b[1m  bold\x1b[0m\n"
        );
        // Already set in, or moving the cursor itself: left alone.
        assert_eq!(margined("   indented\n", &mut at_start), "   indented\n");
        assert_eq!(
            margined("\r\x1b[Kredraw\n", &mut at_start),
            "\r\x1b[Kredraw\n"
        );
        // One space short of the margin gets the rest of it.
        assert_eq!(margined(" x\n", &mut at_start), "  x\n");
        // Mid-line text is not touched.
        margined("abc", &mut at_start);
        assert_eq!(margined("def\n", &mut at_start), "def\n");
    }

    #[test]
    fn printed_lines_keep_both_margins() {
        let text = set_in_width("one two three four five six", 12);
        assert_eq!(text, "  one two\n  three four\n  five six\n");
        // An indented line wraps under its own indent.
        let text = set_in_width("    alpha beta gamma", 14);
        assert_eq!(text, "    alpha beta\n    gamma\n");
        // Blank lines stay blank; coloured lines are left alone.
        assert_eq!(set_in_width("a\n\n\x1b[1mb", 12), "  a\n\n\x1b[1mb\n");
    }

    #[test]
    fn counts_are_short() {
        assert_eq!(short(512), "512");
        assert_eq!(short(10_240), "10K");
        assert_eq!(short(9_200), "9.2K");
        assert_eq!(short(32_768), "32K");
        assert_eq!(short(40_000), "40K");
        assert_eq!(short(128_000), "128K");
    }

    #[test]
    fn the_model_bar_reports_the_last_turn() {
        if let Ok(mut stats) = STATS.lock() {
            *stats = Some(TurnStats::default());
        }
        record_usage(&xshell_core::TokenUsage {
            input: 9000,
            output: 240,
            ..Default::default()
        });
        let bars = Bars {
            model: "qwen3:8b".into(),
            window: Some(128_000),
            ..Bars::default()
        };
        let bar = model_bar_line(&bars, 100);
        assert!(bar.contains("qwen3:8b") && bar.contains("ready"), "{bar}");
        assert!(bar.contains("9.2K/128K"), "{bar}");
        assert!(bar.contains('━'), "{bar}");
    }

    #[test]
    fn replies_keep_styling_but_not_colours() {
        assert_eq!(uncoloured_sgr("1;32"), "\x1b[1m");
        assert_eq!(uncoloured_sgr("0"), FAINT);
        assert_eq!(uncoloured_sgr(""), FAINT);
        assert_eq!(uncoloured_sgr("38;5;42;3"), "\x1b[3m");
        assert_eq!(uncoloured_sgr("38;2;1;2;3"), "");
        assert_eq!(uncoloured_sgr("22"), FAINT);
    }

    #[test]
    fn xshell_glitches_into_the_galaxy_and_back() {
        let plain = |text: String| -> String {
            text.split('\x1b')
                .map(|part| part.split_once('m').map_or(part, |(_, rest)| rest))
                .collect()
        };
        assert!(matches!(stage(true, 0.1, None), Stage::Glitch(amount) if amount < 0.5));
        assert_eq!(stage(true, 10.0, None), Stage::Thinking);
        assert_eq!(stage(false, 10.0, None), Stage::Ready);
        let just_ended = Some(Instant::now());
        assert!(matches!(stage(false, 10.0, just_ended), Stage::Glitch(amount) if amount > 0.9));
        assert_eq!(plain(dot_cells(Stage::Ready, 0.0, false)), "xshell");
        // A failed endpoint turns it white.
        assert!(dot_cells(Stage::Ready, 0.0, true).contains(&white()));
        for step in 0..40 {
            let seconds = step as f32 * 0.1;
            for stage in [
                Stage::Glitch(step as f32 / 40.0),
                Stage::Thinking,
                Stage::Echo(step as f32 / 40.0),
            ] {
                let shown = plain(dot_cells(stage, seconds, false));
                assert_eq!(shown.chars().count(), DOT_CELLS, "{shown:?}");
            }
        }
        assert_ne!(
            dot_cells(Stage::Thinking, 2.0, false),
            dot_cells(Stage::Thinking, 2.6, false),
            "it turns"
        );
    }

    #[test]
    fn the_scanner_sweeps_and_blends_in() {
        let plain = |text: String| -> String {
            text.split('\x1b')
                .map(|part| part.split_once('m').map_or(part, |(_, rest)| rest))
                .collect()
        };
        for step in 0..60 {
            let seconds = step as f32 * 0.1;
            assert_eq!(plain(scanner_cells(seconds)).chars().count(), DOT_CELLS);
            let shown = plain(blend_cells(seconds, step as f32 / 60.0));
            assert_eq!(shown.chars().count(), DOT_CELLS, "{shown:?}");
        }
        // The glow is at one end, then the other.
        let brightest = |seconds: f32| {
            scanner(seconds)
                .iter()
                .enumerate()
                .max_by_key(|(_, colour)| colour.1)
                .map(|(cell, _)| cell)
                .unwrap()
        };
        assert_eq!(brightest(0.0), 0);
        assert_eq!(brightest(SCANNER_PERIOD / 2.0), DOT_CELLS - 1);
    }

    #[test]
    fn colour_codes_split_across_writes_are_still_removed() {
        // As `write!(output, "\x1b[{}m{text}\x1b[0m", codes)` sends it.
        let mut at_line_start = true;
        let mut pending = Vec::new();
        let mut shown = Vec::new();
        for piece in ["\x1b[", "1;32", "m", "1.", "\x1b[0m", " item\n"] {
            let mut input = std::mem::take(&mut pending);
            input.extend_from_slice(piece.as_bytes());
            let (out, held) = shape_reply(&input, &mut at_line_start);
            shown.extend(out);
            pending = held;
        }
        let shown = String::from_utf8(shown).unwrap();
        assert!(!shown.contains("32"), "{shown:?}");
        assert_eq!(shown, format!("  {FAINT}\x1b[1m1.{FAINT} item\n"));
    }

    #[test]
    fn approval_prompts_are_unchanged_without_the_frame() {
        assert_eq!(
            approval_prompt("$ ls", "", "[y/N/q]"),
            "Approve `$ ls`? [y/N/q] "
        );
    }

    #[test]
    fn nothing_wraps_into_the_keep_out_columns() {
        let long = format!("{MARGIN}{}", "x".repeat(50));
        let wrapped = hang(&long, 20);
        for row in wrapped.lines() {
            assert!(row.starts_with(MARGIN), "{row:?}");
            assert!(visible_width(row) <= 20, "{row:?}");
        }
        let coloured = hang(&format!("{MARGIN}\x1b[38;5;214mabc\x1b[0m"), 20);
        assert_eq!(visible_width(&coloured), 5);
    }

    #[test]
    fn inputs_carry_a_white_bar_and_a_space_before_the_marker() {
        let shown = input_lines("hello there", 40);
        let first = shown.lines().next().unwrap();
        assert!(first.starts_with("\x1b[1m▌\x1b[0m \x1b[1m›"), "{first:?}");
        let long = input_lines(&"y".repeat(100), 30);
        let rows: Vec<&str> = long.lines().filter(|row| !row.is_empty()).collect();
        assert!(rows.len() >= 4);
        assert!(rows.iter().all(|row| row.starts_with("\x1b[1m▌")));
        assert!(input_lines("$ls", 40).contains('$'));
    }

    #[test]
    fn bars_never_reach_the_last_column() {
        let clipped = clip(&format!("ab\x1b[1mcdef{RESET}gh"), 5);
        assert_eq!(visible_width(&clipped), 4);
        assert!(clipped.contains("\x1b[1m"));
    }

    #[test]
    fn cells_are_fixed_width() {
        assert_eq!(cell("ready", 9), "ready    ");
        assert_eq!(cell("a-very-long-status", 4), "a-ve");
    }

    #[test]
    fn without_the_frame_output_is_unchanged() {
        assert!(!active());
        assert_eq!(tool_request("", "$ ls"), "agent requests: $ ls");
        assert_eq!(tool_result("tool result:\nx\n"), "tool result:\nx\n");
    }
}
