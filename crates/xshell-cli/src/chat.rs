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
pub(crate) const PROMPT: &str = "  › ";
/// The transcript's left margin.
pub(crate) const MARGIN: &str = "  ";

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
    match std::env::var("XSHELL_COLOR_DEPTH").as_deref() {
        Ok("256") => return false,
        Ok("truecolor") | Ok("24bit") => return true,
        _ => {}
    }
    std::env::var("COLORTERM").is_ok_and(|value| value == "truecolor" || value == "24bit")
        || std::env::var("TERM_PROGRAM").is_ok_and(|program| {
            matches!(
                program.as_str(),
                "iTerm.app" | "WezTerm" | "ghostty" | "vscode" | "WarpTerminal"
            )
        })
        || std::env::var("TERM").is_ok_and(|term| {
            term.contains("ghostty") || term.contains("kitty") || term.contains("direct")
        })
}

/// A foreground colour, as 24-bit or 256-colour SGR.
fn fg(r: u8, g: u8, b: u8, fallback: u8) -> String {
    if truecolor() {
        format!("\x1b[38;2;{r};{g};{b}m")
    } else {
        format!("\x1b[38;5;{fallback}m")
    }
}

/// The design's text colours, with 256-colour entries.
fn white() -> String {
    fg(237, 237, 237, 255)
}
fn text() -> String {
    fg(216, 216, 216, 252)
}
fn grey() -> String {
    fg(140, 140, 148, 245)
}
fn dim() -> String {
    fg(110, 110, 118, 242)
}
fn rule_colour() -> String {
    fg(34, 34, 42, 235)
}
fn gold() -> String {
    fg(230, 194, 122, 179)
}
fn tool_gold() -> String {
    fg(168, 141, 92, 137)
}
fn hot_red() -> String {
    fg(255, 0, 95, 197)
}

/// The "xshell" gradient: red into xterm 197 and 161.
const GRADIENT: [(u8, u8, u8, u8); 6] = [
    (255, 59, 78, 203),
    (255, 40, 84, 197),
    (255, 20, 90, 197),
    (255, 0, 95, 197),
    (235, 0, 95, 161),
    (215, 0, 95, 161),
];

fn gradient_name() -> String {
    let mut out = String::from("\x1b[1m");
    for (ch, (r, g, b, fallback)) in "xshell".chars().zip(GRADIENT) {
        out.push_str(&fg(r, g, b, fallback));
        out.push(ch);
    }
    out.push_str(RESET);
    out
}

fn size() -> (usize, usize) {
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
    failed: bool,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static WORKING: AtomicBool = AtomicBool::new(false);
/// The output just printed already ends with a blank line.
static SPACED: AtomicBool = AtomicBool::new(false);
static BARS: Mutex<Option<Bars>> = Mutex::new(None);
static STATS: Mutex<Option<TurnStats>> = Mutex::new(None);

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
    // The design's colours as the terminal's own background and text, so
    // everything printed sits on them, and a clear screen in them.
    if std::env::var("XSHELL_WELCOME_BACKGROUND").map_or(true, |value| value != "terminal") {
        out.push_str(&format!("\x1b]11;{BACKGROUND}\x1b\\"));
    }
    out.push_str("\x1b[0m\x1b[2J");
    out.push_str(&frame_text());
    write_now(&out);
    FrameGuard
}

fn leave() {
    if !ACTIVE.swap(false, Ordering::Relaxed) {
        return;
    }
    WORKING.store(false, Ordering::Relaxed);
    let (_, rows) = size();
    write_now(&format!("\x1b[r\x1b[{rows};1H\x1b[0m\x1b]111\x1b\\\n"));
}

fn write_now(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// The scroll region, the bars, and the cursor at the foot of the
/// transcript.
fn frame_text() -> String {
    let (columns, rows) = size();
    if rows < 6 {
        return String::new();
    }
    let mut out = format!("\x1b[3;{}r", rows - 2);
    out.push_str(&bars_text(columns, rows));
    out.push_str(&format!("\x1b[{};1H", rows - 2));
    out
}

fn bars_text(columns: usize, rows: usize) -> String {
    let bars = BARS
        .lock()
        .ok()
        .and_then(|bars| bars.clone())
        .unwrap_or_default();
    let rule = format!("{}{}{RESET}", rule_colour(), "─".repeat(columns));
    // Header: "xshell", where the chat is, and the classification on the right.
    let place = format!("{}  {}", bars.session, bars.cwd);
    let label = "Unclassified";
    let used = MARGIN.len() + 6 + 3 + place.chars().count();
    let header = if used + label.len() + 3 <= columns {
        format!(
            "{MARGIN}{}   {}{place}{RESET}{}{}{label}{RESET}",
            gradient_name(),
            fg(166, 166, 166, 248),
            " ".repeat(columns - used - label.len() - 2),
            fg(74, 74, 82, 239),
        )
    } else {
        format!(
            "{MARGIN}{}   {}{place}{RESET}",
            gradient_name(),
            fg(166, 166, 166, 248)
        )
    };
    format!(
        "\x1b7\x1b[1;1H\x1b[2K{header}\x1b[2;1H\x1b[2K{rule}\x1b[{};1H\x1b[2K{rule}\x1b[{rows};1H\x1b[2K{}\x1b8",
        rows - 1,
        model_bar_line(&bars, columns),
    )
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
    let mut out = String::from(RESET);
    out.push_str(&frame_text());
    if !first && !SPACED.swap(false, Ordering::Relaxed) {
        out.push('\n');
    }
    write_now(&out);
}

/// Show the input just entered as a white `›` line, as the design draws
/// earlier inputs: the shell's `$` in gold.
pub(crate) fn echo_input(line: &str, prompt: &str) {
    if !active() || line.contains('\n') || line.is_empty() {
        return;
    }
    let (columns, _) = size();
    let width = prompt.chars().count() + line.chars().count();
    let rows = width.div_ceil(columns.max(1)).max(1);
    // The terminal's own text colour, bold, so its theme applies.
    // A shell command's gold `$` takes the place of the `›`.
    let styled_line = match line.strip_prefix('$') {
        Some(rest) => format!("{MARGIN}\x1b[1m{}${RESET}\x1b[1m{rest}", gold()),
        None => format!("{MARGIN}\x1b[1m›{RESET} \x1b[1m{line}"),
    };
    write_now(&format!("\x1b[0m\x1b[{rows}F{styled_line}{RESET}\x1b[K\n"));
}

/// An agent turn is starting: the model bar says so and keeps time.
pub(crate) fn turn_started() {
    if let Ok(mut stats) = STATS.lock() {
        *stats = Some(TurnStats {
            started: Some(Instant::now()),
            ..TurnStats::default()
        });
    }
    if !active() {
        return;
    }
    WORKING.store(true, Ordering::Relaxed);
    std::thread::spawn(|| {
        while WORKING.load(Ordering::Relaxed) && active() {
            redraw_model_bar();
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

fn redraw_model_bar() {
    let (columns, rows) = size();
    if rows < 6 {
        return;
    }
    let bars = BARS
        .lock()
        .ok()
        .and_then(|bars| bars.clone())
        .unwrap_or_default();
    write_now(&format!(
        "\x1b7\x1b[{rows};1H\x1b[2K{}\x1b8",
        model_bar_line(&bars, columns)
    ));
}

/// A model response reported its token counts.
pub(crate) fn record_usage(usage: &xshell_core::TokenUsage) {
    if let Ok(mut stats) = STATS.lock()
        && let Some(stats) = stats.as_mut()
    {
        stats.output_tokens += usage.output;
        stats.context_tokens = usage.input + usage.cache_read + usage.cache_write + usage.output;
    }
}

/// The agent turn ended.
pub(crate) fn turn_finished(failed: bool) {
    WORKING.store(false, Ordering::Relaxed);
    // A reply ends with its own blank line.
    SPACED.store(true, Ordering::Relaxed);
    if let Ok(mut stats) = STATS.lock()
        && let Some(stats) = stats.as_mut()
    {
        stats.elapsed = stats.started.map(|started| started.elapsed());
        stats.failed = failed;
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
    let status = if working {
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
    let speed = stats
        .as_ref()
        .filter(|_| !working)
        .and_then(|stats| {
            let seconds = stats.elapsed?.as_secs_f64();
            (stats.output_tokens > 0 && seconds >= 0.1)
                .then(|| format!("{:.1} tok/s", stats.output_tokens as f64 / seconds))
        })
        .unwrap_or_default();
    let time = elapsed
        .map(|elapsed| format!("{:.1}s", elapsed.as_secs_f64()))
        .unwrap_or_default();
    let used = stats.as_ref().map_or(0, |stats| stats.context_tokens);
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
    let model: String = bars.model.chars().take(24).collect();
    let left_width = MARGIN.len() + 4 + model.chars().count() + 2 + 9 + 1 + 10 + 1 + 6;
    let right_width = 12 + 1 + 11;
    let gap = columns.saturating_sub(left_width + right_width + 2);
    if !styled() {
        return format!(
            "* {model}  {} {} {:>6}{}{}{} {numbers:>11}",
            cell(status, 9),
            cell(&speed, 10),
            time,
            " ".repeat(gap),
            "━".repeat(full),
            "─".repeat(12 - full)
        );
    }
    let dot = if failed {
        format!(" {}●{RESET} ", fg(85, 85, 92, 240))
    } else if working {
        thinking_dot(
            stats
                .as_ref()
                .and_then(|stats| stats.started)
                .map_or(0.0, |started| started.elapsed().as_secs_f32()),
        )
    } else {
        format!(" {}●{RESET} ", fg(255, 59, 78, 203))
    };
    let mut line = format!(
        "{MARGIN}{dot} {}{model}{RESET}  {}{}{RESET} {}{}{RESET} {}{time:>6}{RESET}",
        white(),
        grey(),
        cell(status, 9),
        grey(),
        cell(&speed, 10),
        dim(),
    );
    if gap > 0 {
        line.push_str(&" ".repeat(gap));
        line.push_str(&format!(
            "{}{}{}{}{RESET} {}{numbers:>11}{RESET}",
            text(),
            "━".repeat(full),
            fg(58, 58, 66, 237),
            "─".repeat(12 - full),
            fg(154, 154, 154, 246),
        ));
    }
    line
}

/// Cells the thinking galaxy spans; braille gives each 2×4 dots.
const DOT_CELLS: usize = 3;

/// The thinking dot, after the design's "galaxy, speckled glitch": the red
/// dot opens into a small tilted two-armed spiral that turns while the
/// model works. Each star takes its own colour from the brand palette and
/// fades toward the rim; each frame a few stars slip a dot sideways and
/// split red or blue, or drop out. Drawn in braille, `DOT_CELLS` cells wide.
fn thinking_dot(seconds: f32) -> String {
    const COLUMNS: usize = DOT_CELLS * 2;
    const ROWS: usize = 4;
    // The design's stars.
    let mut seed: u32 = 0x0d07;
    let mut next = || {
        seed = seed.wrapping_add(0x6D2B_79F5);
        let mut t = seed;
        t = (t ^ (t >> 15)).wrapping_mul(1 | t);
        t = (t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t))) ^ t;
        (t ^ (t >> 14)) as f32 / 4_294_967_296.0
    };
    // It opens from the dot over the first moments of the turn.
    let open = (seconds / 0.8).clamp(0.0, 1.0);
    let morph = open * open * (3.0 - 2.0 * open);
    let (tilt_sin, tilt_cos) = (-0.42f32).sin_cos();
    let frame = (seconds * 10.0) as u32;
    // Light and colour gathered per dot.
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
    // The core: the red dot, paling a little as the galaxy opens.
    let core = super_lerp([255.0, 59.0, 78.0], [255.0, 210.0, 220.0], morph * 0.4);
    add(centre.0 - 0.5, centre.1 - 0.5, 1.0, core);
    if morph < 0.3 {
        add(centre.0 - 0.5, centre.1 + 0.5, 1.0, core);
        add(centre.0 + 0.5, centre.1 - 0.5, 1.0, core);
        add(centre.0 + 0.5, centre.1 + 0.5, 1.0, core);
    }
    let angle = seconds * 2.4;
    for i in 0..46u32 {
        let r = 0.15 + next().powf(0.9) * 0.85;
        let theta = (i % 2) as f32 * std::f32::consts::PI + r * 4.6 + (next() - 0.5) * 0.7;
        let hue = next();
        if morph < 0.03 {
            continue;
        }
        // Speckled glitch: a few stars each frame drop out, or slip a dot
        // and split red or blue.
        let roll = (crate::splash_hash(i as i32, frame as i32) % 1000) as f32 / 1000.0;
        if roll < 0.03 {
            continue;
        }
        let slip = if roll < 0.06 {
            -1.0
        } else if roll < 0.09 {
            1.0
        } else {
            0.0
        };
        let a = theta + angle * (1.0 + 0.2 * (1.0 - r));
        let reach = r * morph;
        let (x, y) = (reach * a.cos(), reach * a.sin() * 0.6);
        let (x, y) = (x * tilt_cos - y * tilt_sin, x * tilt_sin + y * tilt_cos);
        let column = centre.0 + x * (COLUMNS as f32 / 2.0) + slip;
        let row = centre.1 + y * (ROWS as f32 / 2.0) * 1.6;
        let rgb = if slip < 0.0 {
            [255.0, 60.0, 80.0]
        } else if slip > 0.0 {
            [90.0, 140.0, 255.0]
        } else {
            brand(hue * 0.6 + seconds / 24.0)
        };
        add(column, row, (0.5 + 0.5 * (1.0 - r)) * morph, rgb);
    }
    // Braille: a dot's (column, row) in its 2×4 cell to its bit.
    let bit = |column: usize, row: usize| -> u32 {
        match (column, row) {
            (0, 3) => 0x40,
            (1, 3) => 0x80,
            (0, row) => 1 << row,
            (_, row) => 0x08 << row,
        }
    };
    let mut out = String::new();
    for cell in 0..DOT_CELLS {
        let mut bits = 0u32;
        let mut sum = [0.0f32; 3];
        let mut total = 0.0f32;
        for row in 0..ROWS {
            for column in 0..2 {
                let at = row * COLUMNS + cell * 2 + column;
                if light[at] >= 0.35 {
                    bits |= bit(column, row);
                    total += light[at];
                    for (s, c) in sum.iter_mut().zip(colour[at]) {
                        *s += c;
                    }
                }
            }
        }
        if bits == 0 {
            out.push(' ');
            continue;
        }
        // The cell's colour: its stars' mix, dimmer where they are faint.
        let level = (total / bits.count_ones() as f32).min(1.0);
        let mix = sum.map(|channel| channel / total.max(1e-3) * (0.55 + 0.45 * level));
        let to = |channel: f32| channel.round().clamp(0.0, 255.0) as u8;
        let (r, g, b) = (to(mix[0]), to(mix[1]), to(mix[2]));
        let ch = char::from_u32(0x2800 + bits).unwrap_or('⠁');
        out.push_str(&format!("{}{ch}", fg(r, g, b, nearest_brand_256(r, g, b))));
    }
    out.push_str(RESET);
    out
}

fn super_lerp(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// The brand palette, looping red → hot red (197) → crimson (161) →
/// orange (208), as the welcome screen's mark uses it.
fn brand(t: f32) -> [f32; 3] {
    const STOPS: [[f32; 3]; 5] = [
        [255.0, 59.0, 78.0],
        [255.0, 0.0, 95.0],
        [215.0, 0.0, 95.0],
        [255.0, 135.0, 0.0],
        [255.0, 59.0, 78.0],
    ];
    let t = t.rem_euclid(1.0) * 4.0;
    let index = (t as usize).min(3);
    super_lerp(STOPS[index], STOPS[index + 1], t - index as f32)
}

/// The 256-colour entry for a dot colour: red, the brand reds and orange.
fn nearest_brand_256(r: u8, g: u8, b: u8) -> u8 {
    const ENTRIES: [(u8, u8, u8, u8); 6] = [
        (255, 59, 78, 203),
        (255, 0, 95, 197),
        (215, 0, 95, 161),
        (255, 135, 0, 208),
        (90, 140, 255, 69),
        (255, 210, 220, 224),
    ];
    let distance = |(er, eg, eb, _): &(u8, u8, u8, u8)| {
        let d = |x: u8, y: u8| (i32::from(x) - i32::from(y)).pow(2);
        d(r, *er) + d(g, *eg) + d(b, *eb)
    };
    ENTRIES
        .iter()
        .min_by_key(|entry| distance(entry))
        .map_or(203, |entry| entry.3)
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
    format!(
        "{MARGIN}{}{tag}agent requests: {RESET}{summary}{RESET}",
        dim()
    )
}

/// A tool result, as the design shows it: a dim label and grey output.
pub(crate) fn tool_result(formatted: &str) -> String {
    if !active() {
        return formatted.to_owned();
    }
    let mut out = String::new();
    for (index, line) in formatted.lines().enumerate() {
        let colour = if index == 0 { dim() } else { grey() };
        out.push_str(&format!("{MARGIN}{colour}{line}{RESET}\n"));
    }
    out
}

/// Standard output for an agent's reply, set in by the margin while the
/// frame is drawn.
pub(crate) struct Out {
    inner: std::io::Stdout,
    at_line_start: bool,
}

impl Out {
    pub(crate) fn new() -> Self {
        Self {
            inner: std::io::stdout(),
            at_line_start: true,
        }
    }
}

impl Write for Out {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if !active() {
            return self.inner.write(buffer);
        }
        let mut out = Vec::with_capacity(buffer.len() + 16);
        let mut index = 0;
        while index < buffer.len() {
            let byte = buffer[index];
            if self.at_line_start && byte != b'\n' {
                out.extend_from_slice(MARGIN.as_bytes());
                out.extend_from_slice(FAINT.as_bytes());
                self.at_line_start = false;
            }
            // The renderer's styling, without its colours.
            if byte == 0x1b
                && buffer.get(index + 1) == Some(&b'[')
                && let Some(length) = buffer[index + 2..]
                    .iter()
                    .position(|byte| (0x40..=0x7e).contains(byte))
                && buffer[index + 2 + length] == b'm'
            {
                let parameters = String::from_utf8_lossy(&buffer[index + 2..index + 2 + length]);
                out.extend_from_slice(uncoloured_sgr(&parameters).as_bytes());
                index += 2 + length + 1;
                continue;
            }
            out.push(byte);
            if byte == b'\n' {
                self.at_line_start = true;
            }
            index += 1;
        }
        self.inner.write_all(&out)?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Faint text in the terminal's own colour: replies, set back from the
/// inputs.
const FAINT: &str = "\x1b[0;2m";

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

/// The line being typed, as the editor shows it: once it starts with `$`,
/// the `$` turns gold and takes the place of the `›`. The text is drawn
/// two columns left, over the `› `, and two spaces after it bring the
/// cursor back to where the editor expects it.
pub(crate) fn highlight_input(line: &str) -> Option<String> {
    if !active() {
        return None;
    }
    let rest = line.strip_prefix('$')?;
    Some(format!("\x1b[2D\x1b[1m{}${RESET}{rest}  ", gold()))
}

/// The prompt as the editor shows it: the current input's `›` in hot red
/// (xterm 197).
pub(crate) fn highlight_prompt(prompt: &str) -> Option<String> {
    if !styled() {
        return None;
    }
    let rest = prompt.strip_prefix(PROMPT)?;
    Some(format!("{MARGIN}\x1b[1m{}›{RESET} {rest}", hot_red()))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_thinking_dot_opens_into_a_turning_galaxy() {
        let visible = |seconds: f32| -> usize {
            thinking_dot(seconds)
                .chars()
                .filter(|ch| ('\u{2800}'..='\u{28ff}').contains(ch))
                .map(|ch| (ch as u32 - 0x2800).count_ones() as usize)
                .sum()
        };
        let width = |seconds: f32| {
            let dot = thinking_dot(seconds);
            let plain: String = dot
                .split('\x1b')
                .map(|part| part.split_once('m').map_or(part, |(_, rest)| rest))
                .collect();
            plain.chars().count()
        };
        for step in 0..60 {
            assert_eq!(
                width(step as f32 * 0.1),
                DOT_CELLS,
                "always {DOT_CELLS} cells"
            );
        }
        assert!(visible(0.0) <= 4, "a dot at first");
        assert!(visible(2.0) > 6, "a galaxy once open");
        assert_ne!(thinking_dot(2.0), thinking_dot(2.5), "it turns");
    }

    #[test]
    fn the_shell_dollar_is_drawn_only_in_the_frame() {
        assert!(!active());
        assert_eq!(highlight_input("$ls"), None);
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
