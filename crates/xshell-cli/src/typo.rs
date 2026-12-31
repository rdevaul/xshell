//! A mistyped `//command`: the closest real one is offered, ⏎ runs it and
//! esc (or any other key) drops the line.

use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsRawFd;

/// The control commands, without their `//`.
const COMMANDS: &[&str] = &[
    "agent", "attach", "audit", "close", "connect", "detach", "exit", "help", "history", "limits",
    "model", "models", "name", "new", "quit", "resume", "session", "sessions", "status", "stop",
    "switch", "think", "thinking", "tools", "view",
];

/// Edits (insert, delete, replace, swap two neighbours) from `a` to `b`.
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// The command `name` most likely meant: the only one it begins, else the
/// nearest within two edits (one for short names). None when nothing is
/// close, or two are equally close.
pub(crate) fn suggest(name: &str) -> Option<&'static str> {
    if name.is_empty() || COMMANDS.contains(&name) {
        return None;
    }
    // //Help is not //help, but surely meant it.
    let name = name.to_lowercase();
    if COMMANDS.contains(&name.as_str()) {
        return COMMANDS.iter().copied().find(|command| *command == name);
    }
    let starts: Vec<&str> = COMMANDS
        .iter()
        .copied()
        .filter(|command| command.starts_with(&name))
        .collect();
    // The only command it begins, or the shortest when the others are that
    // one spelled longer (session, sessions).
    if let Some(shortest) = starts.iter().min_by_key(|command| command.len())
        && starts.iter().all(|command| command.starts_with(shortest))
    {
        return Some(shortest);
    }
    let allowed = if name.chars().count() <= 3 { 1 } else { 2 };
    let mut scored: Vec<(usize, &str)> = COMMANDS
        .iter()
        .map(|command| (distance(&name, command), *command))
        .filter(|(edits, _)| *edits <= allowed)
        .collect();
    scored.sort();
    match scored.as_slice() {
        [] => None,
        [(_, only)] => Some(only),
        [(first, best), (second, _), ..] if first < second => Some(best),
        _ => None,
    }
}

/// The line with its command name replaced by `command`, its arguments as
/// typed.
pub(crate) fn corrected(line: &str, name: &str, command: &str) -> String {
    let rest = line
        .trim()
        .strip_prefix("//")
        .and_then(|after| after.strip_prefix(name))
        .unwrap_or("");
    format!("//{command}{rest}")
}

/// Offer `suggested` for `typed` and wait for one key: true for ⏎. Off a
/// terminal nobody can answer, so the line is not run.
pub(crate) fn confirm(typed: &str, suggested: &str) -> bool {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        eprintln!("xshell: unknown control command {typed}; did you mean {suggested}?");
        return false;
    }
    let fd = stdin.as_raw_fd();
    // SAFETY: termios is plain data that tcgetattr fills.
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `saved` is a live termios for tcgetattr to fill.
    if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
        return false;
    }
    let mut raw = saved;
    raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    // Keys typed before the question was asked do not answer it.
    // SAFETY: `raw` is a valid termios copied from the terminal's own.
    unsafe {
        libc::tcsetattr(fd, libc::TCSAFLUSH, &raw);
    }
    let mut out = std::io::stdout();
    let _ = write!(out, "{}", crate::chat::suggestion(typed, suggested));
    crate::glow::turn(crate::glow::Tone::Person);
    let _ = out.flush();
    let mut byte = [0u8; 1];
    let yes = matches!(stdin.lock().read(&mut byte), Ok(1) if byte[0] == b'\r' || byte[0] == b'\n');
    // Drop the rest of an escape sequence, then put the terminal back.
    // SAFETY: `saved` is the termios tcgetattr filled above.
    unsafe {
        libc::tcsetattr(fd, libc::TCSAFLUSH, &saved);
    }
    let _ = write!(out, "\r\x1b[K");
    let _ = out.flush();
    yes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_misses_find_the_command() {
        assert_eq!(suggest("sesion"), Some("session"));
        assert_eq!(suggest("sesions"), Some("sessions"));
        assert_eq!(suggest("modles"), Some("models"));
        assert_eq!(suggest("sessoins"), Some("sessions"));
        assert_eq!(suggest("hepl"), Some("help"));
        assert_eq!(suggest("modle"), Some("model"));
        assert_eq!(suggest("stauts"), Some("status"));
        assert_eq!(suggest("swtich"), Some("switch"));
        assert_eq!(suggest("nwe"), Some("new"));
        assert_eq!(suggest("ses"), Some("session"));
        assert_eq!(suggest("nam"), Some("name"));
        assert_eq!(suggest("thinkng"), Some("thinking"));
        assert_eq!(suggest("Help"), Some("help"));
    }

    #[test]
    fn nothing_close_suggests_nothing() {
        assert_eq!(suggest("banana"), None);
        assert_eq!(suggest("help"), None);
        assert_eq!(suggest(""), None);
        // "s" begins several commands.
        assert_eq!(suggest("s"), None);
    }

    #[test]
    fn the_arguments_are_kept() {
        assert_eq!(
            corrected("//modle use rexl3", "modle", "model"),
            "//model use rexl3"
        );
        assert_eq!(
            corrected("  //sesions", "sesions", "sessions"),
            "//sessions"
        );
    }
}
