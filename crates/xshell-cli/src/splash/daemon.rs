//! The session service for the welcome screen's setup: find `xshelld`,
//! install it as this user's service, wait for it to answer, and on Linux
//! keep it running after logout. Everything here runs a process or touches
//! a socket, so the screen calls it off its own thread.

use crate::config::XshellConfig;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The `xshelld` beside this `xshell`, else the first one on `PATH`.
pub fn find() -> Option<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok().or(Some(exe)))
        .and_then(|exe| exe.parent().map(|directory| directory.join("xshelld")))
        .filter(|path| path.is_file());
    beside.or_else(|| {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|directory| directory.join("xshelld"))
                .find(|path| path.is_file())
        })
    })
}

/// Whether a daemon answers on the socket the configuration names.
pub fn answers(config_path: &Path) -> bool {
    let Ok((config, _)) = XshellConfig::load(Some(config_path)) else {
        return false;
    };
    let Some(socket) = config.session_fabric.resolved_socket() else {
        return false;
    };
    matches!(
        xshell_session::SessionClient::probe(&socket, env!("CARGO_PKG_VERSION")),
        Ok(xshell_session::SessionHandshake::Opened { .. })
    )
}

/// The last line of a command's output worth showing, for an error.
fn last_line(output: &std::process::Output) -> String {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("no output")
        .to_owned()
}

/// `xshelld service install` with this configuration: write the per-user
/// unit (a launchd agent or a systemd user unit) and start it. Reinstalling
/// restarts a running daemon, so it picks up the setup's answers.
pub fn install(xshelld: &Path, config_path: &Path) -> Result<(), String> {
    let output = Command::new(xshelld)
        .arg("--config")
        .arg(config_path)
        .args(["service", "install"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {}: {error}", xshelld.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(last_line(&output))
    }
}

/// Open the system settings where a background item is allowed: Login
/// Items on macOS. Nothing to open elsewhere.
pub fn open_settings() -> bool {
    cfg!(target_os = "macos")
        && Command::new("open")
            .arg("x-apple.systempreferences:com.apple.LoginItems-Settings.extension")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

fn user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default()
}

/// On Linux, whether systemd stops this user's services at logout, which
/// stops `xshelld` with them. Elsewhere, and when it cannot be told, false.
pub fn needs_linger() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    Command::new("loginctl")
        .args(["show-user", &user(), "--property=Linger"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "Linger=no")
}

/// `sudo loginctl enable-linger USER`, with the password on standard input
/// and nothing cached (`-k`), so the password is used once and kept nowhere.
pub fn enable_linger(password: &str) -> Result<(), String> {
    let mut child = Command::new("sudo")
        .args(["-S", "-k", "-p", "", "loginctl", "enable-linger", &user()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot run sudo: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{password}");
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("sudo did not finish: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    if text.contains("incorrect password") || text.contains("Sorry, try again") {
        Err("That password was not accepted. Try again.".into())
    } else {
        Err(last_line(&output))
    }
}
