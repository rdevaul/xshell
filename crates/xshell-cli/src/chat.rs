//! The chat screen's frame around the REPL: a header bar when the chat
//! starts, the `›` prompt, and the model bar after each agent turn (model
//! dot, model, status, speed, time and how full the context is). See
//! docs/chat-screen.md. The REPL itself, its routes and its output are
//! unchanged; this only draws around them.

use std::io::IsTerminal;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The prompt for agent input.
pub(crate) const PROMPT: &str = "› ";

const RESET: &str = "\x1b[0m";

/// Whether to style the frame: standard output is a terminal and colour is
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

/// The design's "xshell" gradient, with 256-colour entries.
const GRADIENT: [(u8, u8, u8, u8); 6] = [
    (255, 59, 78, 203),
    (255, 67, 120, 204),
    (255, 75, 162, 205),
    (240, 79, 192, 206),
    (208, 82, 216, 171),
    (179, 84, 239, 135),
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

fn width() -> usize {
    // SAFETY: `winsize` is plain data.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ fills `size` on a terminal descriptor.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    if ok && size.ws_col > 0 {
        usize::from(size.ws_col)
    } else {
        80
    }
}

/// The header bar: "xshell", where the chat is, and a rule under it.
pub(crate) fn header(session: &str, cwd: &str) -> String {
    let rule_width = width().min(120);
    if !styled() {
        return format!("xshell  {session}  {cwd}\n{}\n", "-".repeat(rule_width));
    }
    format!(
        "{}   {}{session}  {cwd}{RESET}\n{}{}{RESET}\n",
        gradient_name(),
        fg(166, 166, 166, 248),
        fg(34, 34, 42, 235),
        "─".repeat(rule_width),
    )
}

/// What the last agent turn reported.
#[derive(Debug, Clone, Default)]
struct TurnStats {
    started: Option<Instant>,
    elapsed: Option<Duration>,
    /// Reply tokens over the whole turn.
    output_tokens: u64,
    /// The last request's prompt: what the context held.
    context_tokens: u64,
    /// Time spent receiving replies, for tokens per second.
    failed: bool,
}

static STATS: Mutex<Option<TurnStats>> = Mutex::new(None);

/// An agent turn is starting.
pub(crate) fn turn_started() {
    if let Ok(mut stats) = STATS.lock() {
        *stats = Some(TurnStats {
            started: Some(Instant::now()),
            ..TurnStats::default()
        });
    }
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
    if let Ok(mut stats) = STATS.lock()
        && let Some(stats) = stats.as_mut()
    {
        stats.elapsed = stats.started.map(|started| started.elapsed());
        stats.failed = failed;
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

/// The model bar: dot, model, status, speed, time, and a gauge of how
/// full the context window is.
pub(crate) fn model_bar(model: &str, window: Option<usize>) -> String {
    let stats = STATS.lock().ok().and_then(|stats| stats.clone());
    let failed = stats.as_ref().is_some_and(|stats| stats.failed);
    let status = if failed { "error" } else { "ready" };
    let speed = stats
        .as_ref()
        .and_then(|stats| {
            let seconds = stats.elapsed?.as_secs_f64();
            (stats.output_tokens > 0 && seconds >= 0.1)
                .then(|| format!("{:.1} tok/s", stats.output_tokens as f64 / seconds))
        })
        .unwrap_or_default();
    let elapsed = stats
        .as_ref()
        .and_then(|stats| stats.elapsed)
        .map(|elapsed| format!("{:.1}s", elapsed.as_secs_f64()))
        .unwrap_or_default();
    let used = stats.as_ref().map_or(0, |stats| stats.context_tokens);
    let (gauge_full, gauge_empty, numbers) = match window {
        Some(window) if window > 0 => {
            let cells = 12;
            let full = if used == 0 {
                0
            } else {
                ((used as f64 / window as f64 * cells as f64).round() as usize).clamp(1, cells)
            };
            (
                "━".repeat(full),
                "─".repeat(cells - full),
                format!("{}/{}", short(used), short(window as u64)),
            )
        }
        _ => (String::new(), String::new(), short(used)),
    };
    let model: String = model.chars().take(24).collect();
    if !styled() {
        return format!(
            "* {model}  {status:<9} {speed:<10} {elapsed:>6}  {gauge_full}{gauge_empty} {numbers}\n"
        );
    }
    let dot = if failed {
        fg(85, 85, 92, 240)
    } else {
        fg(255, 59, 78, 203)
    };
    format!(
        "{dot}●{RESET} {}{model}{RESET}  {}{status:<9} {speed:<10}{RESET}{}{elapsed:>6}{RESET}   {}{gauge_full}{}{gauge_empty}{RESET} {}{numbers}{RESET}\n",
        fg(237, 237, 237, 255),
        fg(140, 140, 148, 245),
        fg(110, 110, 118, 242),
        fg(216, 216, 216, 252),
        fg(58, 58, 66, 237),
        fg(154, 154, 154, 246),
    )
}

/// The prompt as the editor shows it: the current input's `›` in the
/// design's pink-red.
pub(crate) fn highlight_prompt(prompt: &str) -> Option<String> {
    if !styled() {
        return None;
    }
    let rest = prompt.strip_prefix(PROMPT)?;
    Some(format!("\x1b[1m{}›{RESET} {rest}", fg(255, 79, 143, 204)))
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
        turn_started();
        record_usage(&xshell_core::TokenUsage {
            input: 9000,
            output: 240,
            ..Default::default()
        });
        turn_finished(false);
        let bar = model_bar("qwen3:8b", Some(128_000));
        assert!(bar.contains("qwen3:8b") && bar.contains("ready"));
        assert!(bar.contains("9.2K/128K"), "{bar}");
        assert!(!bar.contains("tok/s"), "too quick to measure: {bar}");
    }
}
