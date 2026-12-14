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
