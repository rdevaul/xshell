//! The chat screen after the window changes size (docs/chat-screen.md).
//!
//! The terminal moves everything when it changes size: it wraps rows again
//! at the new width, and drops rows from the bottom or the top. No program
//! is told where things went. One thing holds: the cursor stays with the
//! text it was on. So the screen is put right from the cursor. What the
//! person is typing in (the input line, or a list) is taken away, with the
//! old bottom rows under it, and drawn again at its place for the new size;
//! the transcript stays as the terminal wrapped it and comes down to meet
//! it.
//!
//! Until that is done nothing else draws at a place on the screen: rows
//! counted for one size are other rows in the next. It is done when the
//! size has held for a moment, not all through a drag.

use std::io::{StdoutLock, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

use crate::chat;

/// How often the size is looked at.
const LOOK: Duration = Duration::from_millis(20);
/// How long a reply is held back by a window that keeps changing.
const LONGEST_WAIT: Duration = Duration::from_secs(5);
/// The editor is told of a new width this many times at most, this far
/// apart, until it has drawn its line.
const TOLD: usize = 20;
const TOLD_EVERY: Duration = Duration::from_millis(10);

/// What the screen is drawn for: columns, rows, and rows at the bottom
/// outside the scroll region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fit {
    pub(crate) columns: usize,
    pub(crate) rows: usize,
    pub(crate) bars: usize,
}

static FIT: Mutex<Option<Fit>> = Mutex::new(None);

/// The screen has been drawn for the size and the bottom rows it has now.
pub(crate) fn drawn(columns: usize, rows: usize) {
    if let Ok(mut fit) = FIT.lock() {
        *fit = Some(Fit {
            columns,
            rows,
            bars: chat::bar_rows(),
        });
    }
}

/// What the screen was last drawn for.
pub(crate) fn fit() -> Option<Fit> {
    FIT.lock().ok().and_then(|fit| *fit)
}

/// The window as last seen.
struct Window {
    size: (usize, usize),
    /// When its size last changed.
    changed: Option<Instant>,
    /// Whether it has changed since the screen was drawn, be it back to the
    /// size that was drawn for: every change moves the text.
    stale: bool,
}

static WINDOW: Mutex<Window> = Mutex::new(Window {
    size: (0, 0),
    changed: None,
    stale: false,
});
/// The terminal has said that the window changed.
static SAID: AtomicBool = AtomicBool::new(false);

/// The window, with what happened to it since the last look.
fn window() -> MutexGuard<'static, Window> {
    let mut window = WINDOW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let size = chat::size();
    if window.size == (0, 0) {
        window.size = size;
    }
    if SAID.swap(false, Ordering::Relaxed) || window.size != size {
        window.size = size;
        window.changed = Some(Instant::now());
        window.stale = true;
    }
    window
}

/// How long the size must hold before the screen is drawn for it. In the
/// middle of a drag the terminal is ahead of what it has said, and what is
/// drawn for the size it said lands on the wrong rows. tmux says a new size
/// four times a second at most.
fn quiet() -> Duration {
    static QUIET: OnceLock<Duration> = OnceLock::new();
    *QUIET.get_or_init(|| {
        let tmux = std::env::var_os("TMUX").is_some()
            || std::env::var("TERM")
                .is_ok_and(|term| term.starts_with("tmux") || term.starts_with("screen"));
        Duration::from_millis(if tmux { 280 } else { 60 })
    })
}

/// Whether the size has held long enough to draw for it.
fn settled() -> bool {
    window().changed.is_none_or(|at| at.elapsed() >= quiet())
}

/// Whether the window is still as the screen was drawn for. What draws in
/// the background waits until it is.
pub(crate) fn fits() -> bool {
    if !chat::active() {
        return true;
    }
    let window = window();
    !window.stale && fit().is_none_or(|fit| (fit.columns, fit.rows) == window.size)
}

/// Look at the size while the chat is up, and draw the screen for each new
/// one once it holds.
pub(crate) fn watch() {
    on_change(libc::SA_RESTART);
    std::thread::spawn(|| {
        while chat::active() {
            if !fits() && settled() {
                redraw(false);
            }
            std::thread::sleep(LOOK);
        }
    });
}

/// Draw the screen for the window's size if it was drawn for another one.
/// Whatever writes to the transcript does this first, so that nothing is
/// written into a scroll region of the old size.
pub(crate) fn refit() {
    if !fits() {
        settle();
        redraw(false);
    }
}

/// The terminal, to write to the transcript: held, with the screen drawn
/// for the window's size. What is written must be flushed before it is let
/// go, or it lands after the next change.
pub(crate) fn transcript() -> StdoutLock<'static> {
    // Another change can come before it is held.
    for _ in 0..3 {
        refit();
        let out = std::io::stdout().lock();
        if fits() {
            return out;
        }
    }
    std::io::stdout().lock()
}

/// Draw the screen again, for the size it has.
pub(crate) fn repaint() {
    if chat::active() {
        settle();
        redraw(true);
    }
}

/// Wait for the end of a drag, but not for long.
fn settle() {
    let start = Instant::now();
    while !settled() && start.elapsed() < LONGEST_WAIT {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn redraw(always: bool) {
    // Another program or screen has the terminal; the chat is drawn when it
    // is back.
    if chat::away() || xshell_pty::alternate_screen() {
        return;
    }
    let _drawing = chat::drawing().lock();
    if !always && fits() {
        return;
    }
    let mut out = std::io::stdout().lock();
    let (columns, rows) = {
        let mut window = window();
        window.stale = false;
        window.size
    };
    let bars = if chat::has_room(rows) {
        chat::bar_rows()
    } else {
        0
    };
    let place = Place {
        columns,
        foot: rows - bars,
        bars,
    };
    chat::forget_blank_rows();
    let text = if let Some(text) = typed_text(&place, rows) {
        text
    } else if let Some(text) = crate::picker::redrawn(columns, place.foot) {
        place.with_block(&text, rows)
    } else {
        place.with_transcript(rows)
    };
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
    drop(out);
    drawn(columns, rows);
    chat::forget_last_bar();
    tell_editor(columns);
}

/// Where things go on the screen being drawn.
struct Place {
    columns: usize,
    /// The scroll region's last row, from 1.
    foot: usize,
    /// The rows under it.
    bars: usize,
}

/// What is drawn again at the foot of the transcript: the input line or an
/// open list.
pub(crate) struct Block {
    /// How far the cursor is under its first row now, as the terminal left
    /// it.
    pub(crate) up: usize,
    /// The rows it takes when drawn again.
    pub(crate) rows: usize,
    pub(crate) text: String,
    /// The row (from its first) and column the cursor goes to.
    pub(crate) cursor: (usize, usize),
}

impl Place {
    /// Hide the cursor and give the whole screen back to scrolling.
    /// Setting the region moves the cursor, so it is saved around it.
    const OPEN: &str = "\x1b[?25l\x1b[0m\x1b7\x1b[r\x1b8";

    /// From the row the cursor is on: have the `rows` under it on the
    /// screen (index, which scrolls only at the bottom), blank, then set the
    /// region.
    fn room(&self, rows: usize) -> String {
        let mut out = "\x1bD".repeat(rows);
        if rows > 0 {
            out.push_str(&format!("\x1b[{rows}A"));
        }
        // Blank from the next row: on the cursor's own, it may stand on the
        // last letter, about to wrap, and from the top of the screen tmux
        // keeps what is cleared in the scrollback. Before the region is
        // set, which would stop the cursor at the foot.
        out.push_str("\x1b7\x1b[1E\x1b[J\x1b8");
        out.push_str(&format!("\x1b7\x1b[1;{}r\x1b8", self.foot));
        out
    }

    /// Bring the transcript down until the row the cursor is on is
    /// `above_foot` rows over the foot. The row is not known, and need not
    /// be: a reverse index moves the cursor up until it is on the first row
    /// and scrolls from then on, so the ones left over are the rows missing
    /// at the bottom. Leaves the cursor on the first row.
    fn settle(&self, above_foot: usize) -> String {
        "\x1bM".repeat(self.foot.saturating_sub(1 + above_foot))
    }

    fn at(&self, row: usize, column: usize) -> String {
        format!("\x1b[{};{}H", row.max(1), column + 1)
    }

    fn bottom(&self, rows: usize) -> String {
        if self.bars == 0 {
            return String::new();
        }
        chat::bars_body(self.columns, rows)
    }

    /// The cursor is in the transcript: a turn is writing, or a question
    /// waits for its answer at the end of it.
    fn with_transcript(&self, rows: usize) -> String {
        let mut out = String::from(Self::OPEN);
        out.push_str(&self.room(self.bars));
        // Down from the row it was on, the foot stops it.
        out.push_str(&format!("\x1b7{}\x1b8\x1b[{rows}B", self.settle(0)));
        out.push_str(&format!("\x1b7{}\x1b8", self.bottom(rows)));
        out.push_str(chat::cursor_back());
        out
    }

    /// Take the block the cursor is in away, with all that is under it, and
    /// leave `height` blank rows at the foot of the transcript.
    fn cleared(&self, up: usize, height: usize) -> String {
        let mut out = String::from(Self::OPEN);
        if up > 0 {
            out.push_str(&format!("\x1b[{up}A"));
        }
        out.push_str("\r\x1b[K");
        out.push_str(&self.room(height - 1 + self.bars));
        out.push_str(&self.settle(height - 1));
        out
    }

    fn with_block(&self, block: &Block, rows: usize) -> String {
        // One taller than the screen scrolls as it is drawn.
        let height = block.rows.clamp(1, self.foot);
        let mut out = self.cleared(block.up, height);
        out.push_str(&self.at(self.foot + 1 - height, 0));
        out.push_str(&block.text);
        out.push_str(&self.bottom(rows));
        let under = block.rows.max(1) - 1 - block.cursor.0;
        out.push_str(&self.at(self.foot.saturating_sub(under), block.cursor.1));
        out.push_str(chat::cursor_back());
        out
    }
}

/// The line in the editor (rustyline), as it last drew it.
#[derive(Debug, Clone)]
struct Typed {
    prompt: String,
    line: String,
    pos: usize,
    /// The width the editor believes in.
    columns: usize,
}

static TYPED: Mutex<Option<Typed>> = Mutex::new(None);
/// How often the editor has drawn, and a call when it does.
static DRAWS: Mutex<u64> = Mutex::new(0);
static DREW: Condvar = Condvar::new();
/// What the editor writes before its prompt the next time it draws.
static LEAD: Mutex<String> = Mutex::new(String::new());

fn typed_line() -> MutexGuard<'static, Option<Typed>> {
    TYPED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The prompt the editor drew last.
static PROMPT: Mutex<String> = Mutex::new(String::new());

/// The editor is about to draw `prompt`: what goes before it.
pub(crate) fn prompted(prompt: &str) -> String {
    if let Ok(mut last) = PROMPT.lock() {
        prompt.clone_into(&mut last);
    }
    lead()
}

/// The editor is drawing `line` after its prompt, with the cursor at `pos`.
pub(crate) fn typed(line: &str, pos: usize) {
    let prompt = PROMPT
        .lock()
        .map_or_else(|_| String::new(), |prompt| prompt.clone());
    chat::input_drawn(&prompt, line, pos);
    if !chat::active() {
        return;
    }
    let mut typed = typed_line();
    let columns = match typed.as_ref() {
        Some(typed) => typed.columns,
        // The first time it draws: it has just looked at the width.
        None => {
            take_signal();
            chat::size().0
        }
    };
    *typed = Some(Typed {
        prompt,
        line: line.to_owned(),
        pos,
        columns,
    });
    drop(typed);
    if let Ok(mut draws) = DRAWS.lock() {
        *draws += 1;
        DREW.notify_all();
    }
}

/// The editor is done: the line was entered or left.
pub(crate) fn entered() {
    *typed_line() = None;
}

/// How far the cursor is under the first row of the line being typed.
pub(crate) fn typed_above() -> usize {
    typed_line()
        .as_ref()
        .map_or(0, |typed| typed.laid_out(typed.columns).cursor.0)
}

fn lead() -> String {
    LEAD.lock()
        .map(|mut lead| std::mem::take(&mut *lead))
        .unwrap_or_default()
}

/// Where a line ends and where its cursor is: rows from its first, columns
/// from the left.
#[derive(Debug, PartialEq, Eq)]
struct Layout {
    end: (usize, usize),
    cursor: (usize, usize),
}

/// Where `text` ends after `start`, counted as the editor counts it.
fn end_of(text: &str, start: (usize, usize), columns: usize) -> (usize, usize) {
    let (mut row, mut column) = start;
    for ch in text.chars() {
        let width = match ch {
            '\n' => {
                (row, column) = (row + 1, 0);
                continue;
            }
            '\t' => 8 - column % 8,
            ch => ch.width().unwrap_or(0),
        };
        column += width;
        if column > columns {
            (row, column) = (row + 1, width);
        }
    }
    if column == columns {
        (row, column) = (row + 1, 0);
    }
    (row, column)
}

impl Typed {
    fn laid_out(&self, columns: usize) -> Layout {
        let columns = columns.max(1);
        let start = end_of(&self.prompt, (0, 0), columns);
        Layout {
            end: end_of(&self.line, start, columns),
            cursor: end_of(&self.line[..self.pos], start, columns),
        }
    }

    /// How far under the line's first row the cursor is once the terminal
    /// has wrapped the line at `columns`.
    fn above(&self, columns: usize) -> usize {
        let old = self.laid_out(self.columns);
        let here = self.laid_out(columns);
        // At the end of a line that filled its row the editor went on to
        // the next itself: that stays a row of its own.
        let own_row = self.pos == self.line.len()
            && old.end.1 == 0
            && !self.line.ends_with('\n')
            && here.cursor.1 != 0;
        here.cursor.0 + usize::from(own_row)
    }

    /// Whether the editor draws its line again when told the window is
    /// `columns` wide.
    fn redrawn_at(&self, columns: usize) -> bool {
        let end = self.laid_out(self.columns).end;
        self.columns != columns && (end.0 > 0 || end.1 >= columns)
    }
}

/// The line being typed, for a new size; `None` when nothing is typed in.
///
/// The editor keeps its own account of where its line is, for the width it
/// last knew. When only that account is still true the line is drawn here.
/// When it is not, the editor has to draw: it first clears the rows its line
/// had at the old width, so it is given just those, blank, and then, before
/// its prompt, moves the transcript to fit the rows the line has now.
fn typed_text(place: &Place, rows: usize) -> Option<String> {
    let typed = typed_line().clone()?;
    crate::glow::unmark();
    let up = typed.above(place.columns);
    let now = typed.laid_out(place.columns);
    if !typed.redrawn_at(place.columns) {
        let mut text = chat::painted_input(&typed.prompt, &typed.line);
        if now.end.1 == 0 && now.end.0 > 0 && !typed.line.ends_with('\n') {
            text.push_str("\r\n");
        }
        let block = Block {
            up,
            rows: now.end.0 + 1,
            text,
            cursor: now.cursor,
        };
        // The glow waits a moment before it colours the `›` there.
        chat::input_drawn(&typed.prompt, &typed.line, typed.pos);
        return Some(place.with_block(&block, rows));
    }
    let old = typed.laid_out(typed.columns);
    let had = (old.end.0 + 1).min(place.foot);
    let has = (now.end.0 + 1).min(place.foot);
    let mut lead = if has > had {
        place.at(place.foot, 0) + &"\x1bD".repeat(has - had)
    } else {
        place.at(1, 0) + &"\x1bM".repeat(had - has)
    };
    lead.push_str(&place.at(place.foot + 1 - has, 0));
    if let Ok(mut held) = LEAD.lock() {
        *held = lead;
    }
    let mut text = place.cleared(up, had);
    text.push_str(&place.bottom(rows));
    text.push_str(&place.at(place.foot + 1 - had + old.cursor.0, 0));
    text.push_str(chat::cursor_back());
    Some(text)
}

/// The editor's own handler for the window changing size, and the thread it
/// reads on.
static EDITOR: Mutex<Option<(libc::sighandler_t, libc::pthread_t)>> = Mutex::new(None);

/// The signal is ours, to wake the editor.
static WAKING: AtomicBool = AtomicBool::new(false);

extern "C" fn changed(_signal: libc::c_int) {
    if !WAKING.load(Ordering::Relaxed) {
        SAID.store(true, Ordering::Relaxed);
    }
}

/// Be told when the window changes. Returns what was told before.
fn on_change(flags: libc::c_int) -> Option<libc::sigaction> {
    // SAFETY: `sigaction` is plain data, zero being an empty mask and no
    // flags.
    let mut ours: libc::sigaction = unsafe { std::mem::zeroed() };
    ours.sa_sigaction = changed as extern "C" fn(libc::c_int) as usize;
    ours.sa_flags = flags;
    // SAFETY: as above.
    let mut before: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: both are valid for the call, and the handler only looks at and
    // sets atomics.
    (unsafe { libc::sigaction(libc::SIGWINCH, &ours, &mut before) } == 0).then_some(before)
}

/// The editor draws its line again the moment the window changes, counting
/// rows that are no longer there: it leaves a copy of the line behind, or
/// clears the transcript over it. So the signal is taken from it, and passed
/// on once the screen is as it expects. It puts the signal back itself when
/// it stops reading.
fn take_signal() {
    // Without SA_RESTART the signal ends a read, which is when the editor
    // looks for it.
    let handler = on_change(0)
        .filter(|editors| editors.sa_flags & libc::SA_SIGINFO == 0)
        .map(|editors| editors.sa_sigaction)
        .filter(|handler| ![libc::SIG_DFL, libc::SIG_IGN].contains(handler));
    if let Ok(mut editor) = EDITOR.lock() {
        // SAFETY: always succeeds.
        *editor = handler.map(|handler| (handler, unsafe { libc::pthread_self() }));
    }
}

/// Tell the editor the window is `columns` wide, and wait for it to draw if
/// it is going to.
fn tell_editor(columns: usize) {
    let mut typed = typed_line();
    let Some(line) = typed.as_mut().filter(|line| line.columns != columns) else {
        return;
    };
    let draws = line.redrawn_at(columns);
    line.columns = columns;
    drop(typed);
    let Some((handler, thread)) = EDITOR.lock().ok().and_then(|editor| *editor) else {
        return;
    };
    let Ok(mut count) = DRAWS.lock() else {
        return;
    };
    let before = *count;
    // SAFETY: the address is a one-argument signal handler that sigaction
    // returned. rustyline's writes a byte to a pipe it checks for first.
    let handler: extern "C" fn(libc::c_int) = unsafe { std::mem::transmute(handler) };
    handler(libc::SIGWINCH);
    WAKING.store(true, Ordering::Relaxed);
    // It looks at the pipe when its read is interrupted, and may be busy
    // with a key just now.
    for _ in 0..if draws { TOLD } else { 2 } {
        // SAFETY: the thread is the one that runs the chat, and ends with it.
        unsafe { libc::pthread_kill(thread, libc::SIGWINCH) };
        count = DREW
            .wait_timeout_while(count, TOLD_EVERY, |count| draws && *count == before)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
        if draws && *count != before {
            break;
        }
    }
    drop(count);
    WAKING.store(false, Ordering::Relaxed);
    // Only for the draw it was meant for.
    lead();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(line: &str, pos: usize, columns: usize) -> Typed {
        Typed {
            prompt: "▌ › ".into(),
            line: line.into(),
            pos,
            columns,
        }
    }

    #[test]
    fn a_line_is_laid_out_as_the_editor_does() {
        let at = |line: &str, pos: usize| {
            let layout = typed(line, pos, 20).laid_out(20);
            (layout.end, layout.cursor)
        };
        assert_eq!(at("", 0), ((0, 4), (0, 4)));
        assert_eq!(at("hello", 2), ((0, 9), (0, 6)));
        // A full row: the cursor goes on to the next.
        assert_eq!(at(&"x".repeat(16), 16), ((1, 0), (1, 0)));
        assert_eq!(at(&"x".repeat(40), 0), ((2, 4), (0, 4)));
        assert_eq!(at("a\nbc", 4), ((1, 2), (1, 2)));
        // A wide character that does not fit goes to the next row whole.
        assert_eq!(at(&format!("{}界", "x".repeat(15)), 18), ((1, 2), (1, 2)));
    }

    #[test]
    fn the_cursor_is_found_after_the_terminal_wrapped_the_line() {
        let long = "x".repeat(60);
        // 64 columns with the prompt: one row, then four, then two.
        assert_eq!(typed(&long, 60, 100).above(20), 3);
        assert_eq!(typed(&long, 60, 20).above(40), 1);
        assert_eq!(typed(&long, 0, 20).above(40), 0);
        // It filled two rows of 32 and the cursor went on to a third, which
        // is a row of its own however the others wrap.
        assert_eq!(typed(&long, 60, 32).above(100), 1);
        assert_eq!(typed(&long, 60, 32).above(20), 4);
        assert_eq!(typed(&long, 60, 32).above(16), 4);
    }

    #[test]
    fn the_editor_draws_only_what_it_must() {
        assert!(!typed("short", 5, 100).redrawn_at(100));
        assert!(!typed("short", 5, 100).redrawn_at(40));
        assert!(typed(&"x".repeat(60), 0, 100).redrawn_at(40));
        assert!(typed(&"x".repeat(60), 0, 40).redrawn_at(100));
        assert!(!typed(&"x".repeat(60), 0, 40).redrawn_at(40));
    }
}
