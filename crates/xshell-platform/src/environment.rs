//! Environment variables that xshell keeps from the commands it starts.
//!
//! Two kinds are withheld from every shell xshell starts, whether the model
//! wrote the command or the user typed it:
//!
//! - a variable registered as a credential with
//!   [`protect_credential_variable`], such as a provider's `api_key_env`:
//!   the key is xshell's, not the command's;
//! - xshell's own `XSHELL_*` settings, except the display settings in
//!   [`DISPLAY_VARIABLES`]: they configure this xshell, not a program run
//!   under it.
//!
//! This keeps a value out of a command's own environment. It does not keep
//! the value secret from that command: a process running as the same user
//! can read the environment xshell itself was started with (on Linux from
//! `/proc`, on macOS with `ps`). A secret that commands must not learn has
//! to stay out of xshell's environment, or the commands have to be confined.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::sync::{Mutex, PoisonError};

/// `XSHELL_*` variables a command still receives. They only choose how
/// output is displayed.
pub const DISPLAY_VARIABLES: &[&str] = &["XSHELL_COLOR", "XSHELL_MARKDOWN"];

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

/// Whether a model-authored command receives the variable `name` from the
/// environment of whatever starts it.
pub fn is_agent_variable(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    AGENT_ENVIRONMENT_ALLOWLIST.contains(&name)
        || AGENT_ENVIRONMENT_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

static CREDENTIAL_VARIABLES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Record `name` as holding a credential, such as a configured provider's
/// `api_key_env`. Registered variables are removed from every shell xshell
/// starts, agent or direct. Registration lasts for the life of the process.
pub fn protect_credential_variable(name: &str) {
    if name.is_empty() {
        return;
    }
    CREDENTIAL_VARIABLES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned());
}

/// The variables registered with [`protect_credential_variable`].
pub fn credential_variables() -> BTreeSet<String> {
    CREDENTIAL_VARIABLES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Whether `name` is one of xshell's own settings that a command does not
/// receive.
pub fn is_private_setting(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with("XSHELL_") && !DISPLAY_VARIABLES.contains(&name))
}

/// The names in this process's environment that a command the user typed
/// does not receive: registered credentials and xshell's own settings.
/// A registered credential is listed even when it is not set.
pub fn withheld_from_user_commands() -> Vec<OsString> {
    withheld(
        std::env::vars_os().map(|(name, _)| name),
        &credential_variables(),
    )
}

fn withheld(
    names: impl IntoIterator<Item = OsString>,
    credentials: &BTreeSet<String>,
) -> Vec<OsString> {
    let mut withheld: BTreeSet<OsString> = credentials.iter().map(OsString::from).collect();
    withheld.extend(names.into_iter().filter(|name| is_private_setting(name)));
    withheld.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f27_user_commands_lose_credentials_and_xshell_settings() {
        let credentials = BTreeSet::from(["PROVIDER_KEY".to_owned()]);
        let names = [
            "PATH",
            "XSHELL_CONFIG",
            "XSHELL_SESSION",
            "XSHELL_COLOR",
            "XSHELL_MARKDOWN",
            "XSHELLISH",
            "GITHUB_TOKEN",
        ]
        .map(OsString::from);
        assert_eq!(
            withheld(names, &credentials),
            ["PROVIDER_KEY", "XSHELL_CONFIG", "XSHELL_SESSION"].map(OsString::from)
        );
    }
}
