//! How a client reaches a session host on another machine.
//!
//! A client never speaks to a remote `xshelld` directly. It starts a
//! program that runs a command on the other machine and joins that
//! command's standard input and output to its own, and speaks the session
//! protocol through it. The command it runs there is always one of
//! `xshelld`'s own (`serve-stdio`, `serve-pty-stdio`, `probe`, `service`)
//! or `uname`.
//!
//! That program is OpenSSH unless the configuration names another:
//! `[session_fabric] remote_transport` is its command line, to which the
//! client appends the destination and then the words of the remote
//! command. Anything that keeps that contract can carry a session: a
//! wrapper around `ssh`, another remote shell, or a relay of one's own.
//!
//! The transport is also the connection's authentication. The remote
//! helper trusts whoever the transport let in as the account it runs as,
//! exactly as it trusts an SSH login, so a transport must not carry
//! anyone it has not authenticated.
//!
//! The contract is an interactive byte stream. A carrier that stores and
//! forwards with long delays does not fit it: requests wait for replies,
//! approvals time out and terminals are live.

use anyhow::{Result, bail};
use std::process::Command;
use std::sync::RwLock;

/// The transport when the configuration names none: OpenSSH with no
/// terminal, and `--` so that a destination is never read as an option.
pub const DEFAULT_REMOTE_TRANSPORT: [&str; 3] = ["ssh", "-T", "--"];

/// The configured transport, or `None` for the default.
static CONFIGURED: RwLock<Option<Vec<String>>> = RwLock::new(None);

/// Check a transport's command line: a program, then its own arguments.
pub fn validate_remote_transport(words: &[String]) -> Result<()> {
    let Some(program) = words.first() else {
        bail!("session_fabric.remote_transport is empty; it is a program and its arguments");
    };
    if program.trim().is_empty() {
        bail!("session_fabric.remote_transport names no program");
    }
    Ok(())
}

/// Use `words` as this process's transport to remote session hosts, or
/// the default for `None`. A client sets it once, from its configuration,
/// before it connects anywhere.
pub fn set_remote_transport(words: Option<Vec<String>>) -> Result<()> {
    if let Some(words) = &words {
        validate_remote_transport(words)?;
    }
    *CONFIGURED
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = words;
    Ok(())
}

/// The transport in use: its program and arguments.
pub fn remote_transport() -> Vec<String> {
    CONFIGURED
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_else(|| DEFAULT_REMOTE_TRANSPORT.map(String::from).to_vec())
}

/// A destination is handed to the transport as one argument. It may not
/// be empty, and may not begin with `-`, so that no transport reads it as
/// an option, whether or not its command line ends in `--`.
pub(crate) fn validate_destination(destination: &str) -> Result<()> {
    if destination.trim().is_empty() || destination.starts_with('-') {
        bail!("SSH destination must be non-empty and may not begin with '-'");
    }
    Ok(())
}

/// The command that runs `remote_command` on `destination`: the
/// transport, the destination, then the remote command's words. The
/// caller sets up its standard streams.
pub(crate) fn remote_command(destination: &str, remote_command: &[&str]) -> Result<Command> {
    validate_destination(destination)?;
    let transport = remote_transport();
    let mut command = Command::new(&transport[0]);
    command
        .args(&transport[1..])
        .arg(destination)
        .args(remote_command);
    xshell_platform::descriptors::restrict_inherited_descriptors(&mut command);
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(command: &Command) -> Vec<String> {
        std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|word| word.to_string_lossy().into_owned())
            .collect()
    }

    /// One test, since the transport is one per process.
    #[test]
    fn the_transport_is_ssh_unless_another_is_set() {
        let command = remote_command("box", &["xshelld", "serve-stdio"]).unwrap();
        assert_eq!(
            words(&command),
            ["ssh", "-T", "--", "box", "xshelld", "serve-stdio"]
        );

        set_remote_transport(Some(vec!["carry".into(), "--quiet".into()])).unwrap();
        let command = remote_command("user@box", &["xshelld", "probe"]).unwrap();
        assert_eq!(
            words(&command),
            ["carry", "--quiet", "user@box", "xshelld", "probe"]
        );
        // Whatever the transport, a destination is never an option.
        assert!(remote_command("-oProxyCommand=evil", &["xshelld", "probe"]).is_err());
        assert!(remote_command("  ", &["xshelld", "probe"]).is_err());

        // A transport with no program is refused, and changes nothing.
        assert!(set_remote_transport(Some(Vec::new())).is_err());
        assert!(set_remote_transport(Some(vec![" ".into()])).is_err());
        assert_eq!(remote_transport(), ["carry", "--quiet"]);

        set_remote_transport(None).unwrap();
        assert_eq!(remote_transport(), DEFAULT_REMOTE_TRANSPORT);
    }
}
