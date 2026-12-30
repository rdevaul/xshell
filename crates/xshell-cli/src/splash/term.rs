//! The terminal under the welcome screen: raw mode, the alternate screen,
//! its size, keys, and how many colours it shows.

use super::screen::{Depth, Rgb};
use anyhow::{Result, bail};
use std::io::Write;
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

const STDIN: RawFd = libc::STDIN_FILENO;
const STDOUT: RawFd = libc::STDOUT_FILENO;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    CtrlC,
    CtrlD,
    CtrlU,
}

/// Raw mode on the alternate screen, undone on drop.
pub struct RawTerminal {
    saved: libc::termios,
    pending: Vec<u8>,
}

impl RawTerminal {
    pub fn enter() -> Result<Self> {
        // SAFETY: `termios` is plain data; tcgetattr fills it or fails.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: STDIN is a valid descriptor and `saved` a valid termios.
        if unsafe { libc::tcgetattr(STDIN, &mut saved) } != 0 {
            bail!("standard input is not a terminal");
        }
        let mut raw = saved;
        raw.c_iflag &= !(libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP);
        raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
        raw.c_cc[libc::VMIN] = 0;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: as above; `raw` is a modified copy of the current settings.
        if unsafe { libc::tcsetattr(STDIN, libc::TCSAFLUSH, &raw) } != 0 {
            bail!("cannot put the terminal in raw mode");
        }
        let terminal = Self {
            saved,
            pending: Vec::new(),
        };
        terminal.write("\x1b[?1049h\x1b[?25l\x1b[2J");
        Ok(terminal)
    }

    pub fn write(&self, text: &str) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }

    /// Columns and rows; at least 1×1.
    pub fn size(&self) -> (usize, usize) {
        // SAFETY: `winsize` is plain data.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ fills `size` on a terminal descriptor.
        let ok = unsafe { libc::ioctl(STDOUT, libc::TIOCGWINSZ, &mut size) } == 0;
        if !ok || size.ws_col == 0 || size.ws_row == 0 {
            return (80, 24);
        }
        (usize::from(size.ws_col), usize::from(size.ws_row))
    }

    fn poll(timeout: Duration) -> bool {
        let mut fds = libc::pollfd {
            fd: STDIN,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: one valid pollfd, count 1.
        unsafe { libc::poll(&mut fds, 1, millis) > 0 }
    }

    fn read_available(&mut self) {
        let mut buffer = [0u8; 256];
        loop {
            // SAFETY: reads into a local buffer of the given length.
            let read = unsafe { libc::read(STDIN, buffer.as_mut_ptr().cast(), buffer.len()) };
            if read <= 0 {
                break;
            }
            self.pending.extend_from_slice(&buffer[..read as usize]);
            if (read as usize) < buffer.len() {
                break;
            }
        }
    }

    /// Keys typed within `timeout`.
    pub fn keys(&mut self, timeout: Duration) -> Vec<Key> {
        if self.pending.is_empty() && !Self::poll(timeout) {
            return Vec::new();
        }
        self.read_available();
        // A lone ESC may be the start of a sequence still arriving.
        if self.pending == [0x1b] && Self::poll(Duration::from_millis(30)) {
            self.read_available();
        }
        let (keys, rest) = decode(&self.pending);
        self.pending = rest;
        keys
    }

    /// Send `query` and collect the reply until `done` says it is whole or
    /// `limit` passes. The reply never reaches the key decoder.
    fn ask(&mut self, query: &str, limit: Duration, done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        self.write(query);
        let start = Instant::now();
        let mut reply = Vec::new();
        while start.elapsed() < limit {
            if !Self::poll(limit.saturating_sub(start.elapsed())) {
                break;
            }
            let before = self.pending.len();
            self.read_available();
            reply.extend_from_slice(&self.pending[before..]);
            self.pending.truncate(before);
            if done(&reply) {
                break;
            }
        }
        reply
    }

    /// Ask a terminal that names no colour depth whether it takes 24-bit
    /// colour (DECRQSS of a 24-bit SGR), and its background (OSC 11). DA1
    /// ends the reply, since every terminal answers it.
    pub fn query(&mut self) -> TerminalReport {
        let reply = self.ask(
            "\x1b[48;2;1;2;3m\x1bP$qm\x1b\\\x1b[0m\x1b]11;?\x1b\\\x1b[c",
            Duration::from_millis(150),
            ends_with_da1,
        );
        parse_report(&reply)
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        self.write("\x1b[0m\x1b[2J\x1b[?25h\x1b[?1049l\r");
        // SAFETY: restores the settings read in `enter`.
        unsafe {
            libc::tcsetattr(STDIN, libc::TCSAFLUSH, &self.saved);
        }
    }
}

fn ends_with_da1(reply: &[u8]) -> bool {
    let text = String::from_utf8_lossy(reply);
    text.find("\x1b[?")
        .is_some_and(|start| text[start..].contains('c'))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TerminalReport {
    pub truecolor: bool,
    pub background: Option<Rgb>,
}

pub fn parse_report(reply: &[u8]) -> TerminalReport {
    let text = String::from_utf8_lossy(reply);
    let truecolor = text.contains("1$r") && {
        let normal = text.replace(':', ";");
        normal.contains("48;2;1;2;3") || normal.contains("48;2;;1;2;3")
    };
    let background = text.find("]11;rgb:").and_then(|start| {
        let body = &text[start + 8..];
        let end = body.find(['\x07', '\x1b']).unwrap_or(body.len());
        let parts: Vec<&str> = body[..end].split('/').collect();
        if parts.len() != 3 {
            return None;
        }
        let channel = |hex: &str| -> Option<u8> {
            let value = u32::from_str_radix(hex, 16).ok()?;
            let max = (1u32 << (4 * hex.len() as u32)) - 1;
            Some((value * 255 / max.max(1)) as u8)
        };
        Some(Rgb(
            channel(parts[0])?,
            channel(parts[1])?,
            channel(parts[2])?,
        ))
    });
    TerminalReport {
        truecolor,
        background,
    }
}

/// What the environment says about colour. `None` when it says nothing
/// and the terminal has to be asked.
pub fn depth_from_env(var: impl Fn(&str) -> Option<String>) -> Option<Depth> {
    if let Some(forced) = var("XSHELL_COLOR_DEPTH") {
        match forced.to_ascii_lowercase().as_str() {
            "truecolor" | "24bit" => return Some(Depth::Truecolor),
            "256" => return Some(Depth::Ansi256),
            "none" | "0" => return Some(Depth::None),
            _ => {}
        }
    }
    if var("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return Some(Depth::None);
    }
    let term = var("TERM").unwrap_or_default();
    if term == "dumb" {
        return Some(Depth::None);
    }
    if var("COLORTERM").is_some_and(|value| {
        let value = value.to_ascii_lowercase();
        value == "truecolor" || value == "24bit"
    }) {
        return Some(Depth::Truecolor);
    }
    if term.contains("truecolor")
        || term.contains("direct")
        || [
            "xterm-kitty",
            "xterm-ghostty",
            "alacritty",
            "foot",
            "wezterm",
        ]
        .iter()
        .any(|known| term.starts_with(known))
    {
        return Some(Depth::Truecolor);
    }
    if let Some(program) = var("TERM_PROGRAM") {
        match program.as_str() {
            "iTerm.app" | "WezTerm" | "ghostty" | "vscode" | "Hyper" | "Tabby" | "WarpTerminal" => {
                return Some(Depth::Truecolor);
            }
            // Terminal.app shows 24-bit colour from macOS 26 (Darwin 25).
            "Apple_Terminal" if darwin_major().is_some_and(|major| major < 25) => {
                return Some(Depth::Ansi256);
            }
            _ => {}
        }
    }
    if var("VTE_VERSION")
        .and_then(|version| version.parse::<u32>().ok())
        .is_some_and(|version| version >= 3600)
        || var("KITTY_WINDOW_ID").is_some()
        || var("WT_SESSION").is_some()
    {
        return Some(Depth::Truecolor);
    }
    // The few that still show only 256 colours: the Linux console and GNU
    // screen. Everything else in use today shows 24-bit colour, whether or
    // not it says so (over SSH, COLORTERM is not passed on).
    if term == "linux" || term.starts_with("screen") {
        return Some(Depth::Ansi256);
    }
    Some(Depth::Truecolor)
}

/// The Darwin kernel's major version, on macOS.
fn darwin_major() -> Option<u32> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    // SAFETY: `utsname` is plain data; uname fills it or fails.
    let mut name: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: a valid, writable `utsname`.
    if unsafe { libc::uname(&mut name) } != 0 {
        return None;
    }
    // SAFETY: uname writes a NUL-terminated release string.
    let release = unsafe { std::ffi::CStr::from_ptr(name.release.as_ptr()) };
    release.to_str().ok()?.split('.').next()?.parse().ok()
}

/// Decode keys; returns them and any incomplete sequence left over.
pub fn decode(bytes: &[u8]) -> (Vec<Key>, Vec<u8>) {
    let mut keys = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        match byte {
            0x1b => {
                let rest = &bytes[i + 1..];
                if rest.is_empty() {
                    keys.push(Key::Esc);
                    i += 1;
                    continue;
                }
                if rest[0] == b'[' || rest[0] == b'O' {
                    // CSI or SS3: parameters, then a final byte 0x40–0x7e.
                    let Some(end) = rest[1..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
                        return (keys, bytes[i..].to_vec());
                    };
                    let final_byte = rest[1 + end];
                    match final_byte {
                        b'A' => keys.push(Key::Up),
                        b'B' => keys.push(Key::Down),
                        b'C' => keys.push(Key::Right),
                        b'D' => keys.push(Key::Left),
                        b'Z' => keys.push(Key::BackTab),
                        _ => {}
                    }
                    i += 2 + end + 1;
                } else if rest[0] == b']' || rest[0] == b'P' {
                    // A late terminal reply: skip to its terminator.
                    let end = rest
                        .iter()
                        .position(|b| *b == 0x07)
                        .map(|at| at + 1)
                        .or_else(|| {
                            rest.windows(2)
                                .position(|w| w == b"\x1b\\")
                                .map(|at| at + 2)
                        });
                    match end {
                        Some(end) => i += 1 + end,
                        None => return (keys, bytes[i..].to_vec()),
                    }
                } else {
                    keys.push(Key::Esc);
                    i += 1;
                }
            }
            b'\r' | b'\n' => {
                keys.push(Key::Enter);
                i += 1;
            }
            b'\t' => {
                keys.push(Key::Tab);
                i += 1;
            }
            0x7f | 0x08 => {
                keys.push(Key::Backspace);
                i += 1;
            }
            0x03 => {
                keys.push(Key::CtrlC);
                i += 1;
            }
            0x04 => {
                keys.push(Key::CtrlD);
                i += 1;
            }
            0x15 => {
                keys.push(Key::CtrlU);
                i += 1;
            }
            byte if byte < 0x20 => i += 1,
            _ => {
                let width = match byte {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                };
                if i + width > bytes.len() {
                    return (keys, bytes[i..].to_vec());
                }
                if let Ok(text) = std::str::from_utf8(&bytes[i..i + width]) {
                    keys.extend(text.chars().map(Key::Char));
                }
                i += width;
            }
        }
    }
    (keys, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn colour_depth_follows_the_override_then_the_environment() {
        assert_eq!(
            depth_from_env(env(&[
                ("XSHELL_COLOR_DEPTH", "256"),
                ("COLORTERM", "truecolor")
            ])),
            Some(Depth::Ansi256)
        );
        assert_eq!(
            depth_from_env(env(&[("COLORTERM", "truecolor")])),
            Some(Depth::Truecolor)
        );
        assert_eq!(
            depth_from_env(env(&[("TERM", "xterm-ghostty")])),
            Some(Depth::Truecolor)
        );
        assert_eq!(
            depth_from_env(env(&[("VTE_VERSION", "7600")])),
            Some(Depth::Truecolor)
        );
        assert_eq!(depth_from_env(env(&[("TERM", "dumb")])), Some(Depth::None));
        assert_eq!(depth_from_env(env(&[("NO_COLOR", "1")])), Some(Depth::None));
        // Unannounced (as over SSH): 24-bit, as nearly every terminal is.
        assert_eq!(
            depth_from_env(env(&[("TERM", "xterm-256color")])),
            Some(Depth::Truecolor)
        );
        assert_eq!(
            depth_from_env(env(&[("TERM", "linux")])),
            Some(Depth::Ansi256)
        );
        assert_eq!(
            depth_from_env(env(&[("TERM", "screen-256color")])),
            Some(Depth::Ansi256)
        );
    }

    #[test]
    fn terminal_replies_are_parsed() {
        let reply = b"\x1bP1$r0;48:2::1:2:3m\x1b\\\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\\x1b[?62;22c";
        let report = parse_report(reply);
        assert!(report.truecolor);
        assert_eq!(report.background, Some(Rgb(30, 30, 46)));
        assert!(ends_with_da1(reply));
        let plain = parse_report(b"\x1bP0$r\x1b\\\x1b[?1;2c");
        assert!(!plain.truecolor && plain.background.is_none());
    }

    #[test]
    fn keys_and_split_sequences_are_decoded() {
        let (keys, rest) = decode(b"a\x1b[A\r\x7f\x03\x1b[Z\t");
        assert_eq!(
            keys,
            vec![
                Key::Char('a'),
                Key::Up,
                Key::Enter,
                Key::Backspace,
                Key::CtrlC,
                Key::BackTab,
                Key::Tab
            ]
        );
        assert!(rest.is_empty());
        let (keys, rest) = decode(b"x\x1b[");
        assert_eq!(keys, vec![Key::Char('x')]);
        assert_eq!(rest, b"\x1b[");
        assert_eq!(decode(b"\x1b").0, vec![Key::Esc]);
        assert_eq!(decode("é".as_bytes()).0, vec![Key::Char('é')]);
        assert!(decode(b"\x1b]11;rgb:0/0/0\x07").0.is_empty());
    }
}
