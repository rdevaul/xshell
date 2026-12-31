//! Small path helpers shared across the CLI.

use std::env;
use std::path::{Path, PathBuf};

/// A path for display on one line: the home directory shortened to `~`, and
/// any control or invisible character in a name shown as an escape. A
/// directory can be named anything, including a terminal control sequence.
pub(crate) fn compact_path(path: &Path) -> String {
    if let Some(home) = env::var_os("HOME").map(PathBuf::from)
        && let Ok(relative) = path.strip_prefix(home)
    {
        return format!("~/{}", shown_path(relative));
    }
    shown_path(path)
}

/// A path for display on one line, with nothing in it that could change the
/// terminal.
pub(crate) fn shown_path(path: &Path) -> String {
    xshell_view::escape_for_prompt(&path.display().to_string())
}

/// An error and its causes for display. The text can quote a remote daemon,
/// a provider or a file name, so terminal control sequences are removed.
pub(crate) fn shown(error: &anyhow::Error) -> String {
    xshell_view::sanitize_terminal_text(&format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn compact_path_leaves_non_home_paths_alone() {
        let path = Path::new("/not-the-home-directory/project");
        assert_eq!(compact_path(path), path.display().to_string());
    }

    #[test]
    fn f22_a_path_or_an_error_cannot_carry_a_control_sequence_to_the_terminal() {
        let path = Path::new("/srv/\x1b]0;title\x07project\u{202e}");
        let shown_as = compact_path(path);
        assert_eq!(shown_as, "/srv/\\u{1b}]0;title\\u{7}project\\u{202e}");

        let error = anyhow::anyhow!("rejected: \x1b]52;c;Zm9v\x07body\x1b[2J")
            .context("request failed\u{202e}");
        assert_eq!(shown(&error), "request failed: rejected: body");
    }
}

/// How many sessions show the `//help` hint at the top of the chat.
const HELP_HINT_SESSIONS: u32 = 10;

/// xshell's own state directory: `$XDG_STATE_HOME/xshell`, else
/// `~/Library/Application Support/xshell` on macOS and
/// `~/.local/state/xshell` elsewhere.
pub(crate) fn state_dir() -> Option<std::path::PathBuf> {
    Some(match std::env::var_os("XDG_STATE_HOME") {
        Some(directory) => std::path::PathBuf::from(directory).join("xshell"),
        None => {
            let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
            if cfg!(target_os = "macos") {
                home.join("Library/Application Support/xshell")
            } else {
                home.join(".local/state/xshell")
            }
        }
    })
}

fn help_hint_file() -> Option<std::path::PathBuf> {
    Some(state_dir()?.join("help-hint-count"))
}

/// Whether this session shows the `//help` hint, counting it if so. The
/// hint shows for the first few sessions, then stays hidden.
pub(crate) fn take_help_hint() -> bool {
    let Some(path) = help_hint_file() else {
        return true;
    };
    take_help_hint_at(&path, HELP_HINT_SESSIONS)
}

pub(crate) fn take_help_hint_at(path: &std::path::Path, sessions: u32) -> bool {
    let shown: u32 = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    if shown >= sessions {
        return false;
    }
    if let Some(directory) = path.parent() {
        let _ = std::fs::create_dir_all(directory);
    }
    let _ = std::fs::write(path, (shown + 1).to_string());
    true
}

#[cfg(test)]
mod help_hint_tests {
    #[test]
    fn the_help_hint_hides_after_its_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state/help-hint-count");
        let shown = (0..5)
            .filter(|_| super::take_help_hint_at(&path, 3))
            .count();
        assert_eq!(shown, 3);
    }
}

/// Milliseconds between animation frames: `XSHELL_FRAME_MS` when set,
/// else `local` here and `remote` over SSH, where every frame crosses the
/// network.
pub(crate) fn frame_ms(local: u64, remote: u64) -> u64 {
    if let Some(ms) = std::env::var("XSHELL_FRAME_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|ms| (10..=2000).contains(ms))
    {
        return ms;
    }
    let over_ssh = ["SSH_CONNECTION", "SSH_TTY", "SSH_CLIENT"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    if over_ssh { remote } else { local }
}
