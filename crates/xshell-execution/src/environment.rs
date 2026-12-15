//! The environment given to shells that xshell starts.
//!
//! Model-authored `run_shell` commands do not inherit the daemon's
//! environment. They receive only the variables named in
//! [`AGENT_ENVIRONMENT_ALLOWLIST`] (plus any `LC_*` locale variable), and
//! never a variable registered as a credential with
//! [`protect_credential_variable`], even if its name is on the allowlist.
//! Provider API keys, cloud and GitHub tokens, and anything else the daemon
//! happens to have are therefore absent unless a shell startup file the
//! command's shell reads (for zsh, `~/.zshenv`) sets them again.
//!
//! Direct `$` commands, which the user types, keep the daemon's environment
//! except for the registered credential variables and xshell's own
//! `XSHELL_*` settings (see [`xshell_platform::environment`]): the provider
//! key is xshell's, not the command's, and is removed from both.
//!
//! This is not secrecy from the command. A command runs as the daemon's
//! user and can read the environment the daemon was started with, through
//! `/proc` on Linux and `ps` on macOS. The allowlist keeps a key from being
//! handed to every program by default; keeping it from a command that looks
//! for it needs the confinement described in `docs/shell-sandbox.md`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use tokio::process::Command;
pub use xshell_platform::environment::protect_credential_variable;
use xshell_platform::environment::{credential_variables, withheld_from_user_commands};

/// Variables passed through to model-authored shell commands. They locate
/// tools and the user's files, and set the locale, terminal type, temporary
/// directory, and time zone. None carries a credential.
///
/// This list is a constant; making it configurable in daemon configuration is
/// a follow-up.
pub const AGENT_ENVIRONMENT_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TERM",
    "COLORTERM",
    "TMPDIR",
    "TZ",
];

/// Variable-name prefixes passed through as well (locale categories).
const AGENT_ENVIRONMENT_PREFIXES: &[&str] = &["LC_"];

fn is_allowlisted(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    AGENT_ENVIRONMENT_ALLOWLIST.contains(&name)
        || AGENT_ENVIRONMENT_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// The environment a model-authored command receives, drawn from `source`.
fn agent_environment(
    source: impl IntoIterator<Item = (OsString, OsString)>,
    credentials: &BTreeSet<String>,
) -> Vec<(OsString, OsString)> {
    source
        .into_iter()
        .filter(|(name, _)| is_allowlisted(name))
        .filter(|(name, _)| name.to_str().is_none_or(|name| !credentials.contains(name)))
        .collect()
}

/// Replace `command`'s environment with the agent allowlist.
pub(crate) fn apply_agent_environment(command: &mut Command) {
    command.env_clear().envs(agent_environment(
        std::env::vars_os(),
        &credential_variables(),
    ));
}

/// Remove from `command`'s otherwise inherited environment what a command
/// the user typed does not receive: the registered credential variables and
/// xshell's own `XSHELL_*` settings.
pub(crate) fn remove_credentials(command: &mut Command) {
    for name in withheld_from_user_commands() {
        command.env_remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        items
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    #[test]
    fn f18_agent_environment_keeps_only_allowlisted_variables() {
        let credentials = BTreeSet::from(["TERM".to_owned()]);
        let kept = agent_environment(
            pairs(&[
                ("PATH", "/bin"),
                ("HOME", "/home/u"),
                ("LC_ALL", "C"),
                ("OPENAI_API_KEY", "secret"),
                ("GITHUB_TOKEN", "secret"),
                ("AWS_SECRET_ACCESS_KEY", "secret"),
                // Allowlisted by name but registered as a credential.
                ("TERM", "secret"),
            ]),
            &credentials,
        );
        assert_eq!(
            kept,
            pairs(&[("PATH", "/bin"), ("HOME", "/home/u"), ("LC_ALL", "C")])
        );
    }
}
