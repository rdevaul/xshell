//! `//audit on`: the audit service for this user, set up from the chat.
//!
//! This is the same-user deployment the auditing guide describes: logs
//! that are hash-chained and signed, kept in a private directory, written
//! by `xshell-auditd` running as this user under launchd or systemd. It
//! catches changes made by mistake and any change made outside this
//! account, not one made by a command running as this user; the protected
//! deployment (a service account, root) is set up by hand (docs/auditing.md).
//!
//! Turning auditing off is not offered here: an agent that can type
//! `//audit off` could hide what it does. It is a configuration change.

use anyhow::{Context, Result, bail};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const LABEL: &str = "com.xshell.xshell-auditd";
const UNIT: &str = "xshell-auditd.service";

/// Where the logs and the socket go: a private `audit` directory in
/// xshell's state directory.
pub(crate) struct Paths {
    pub base: PathBuf,
    pub directory: PathBuf,
    pub socket: PathBuf,
}

pub(crate) fn paths() -> Result<Paths> {
    let base = crate::util::state_dir()
        .context("HOME is not set, so there is nowhere to keep the audit logs")?
        .join("audit");
    Ok(Paths {
        directory: base.join("logs"),
        socket: base.join("audit.sock"),
        base,
    })
}

/// A program beside this `xshell`, else on `PATH`.
fn find(program: &str) -> Option<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok().or(Some(exe)))
        .and_then(|exe| exe.parent().map(|directory| directory.join(program)))
        .filter(|path| path.is_file());
    beside.or_else(|| {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|directory| directory.join(program))
                .find(|path| path.is_file())
        })
    })
}

fn private_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot make {} private", path.display()))
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The launchd agent: `xshell-auditd --config CONFIG`, kept running.
fn plist(auditd: &Path, config: &Path, logs: &Path) -> String {
    let arguments = [
        auditd.display().to_string(),
        "--config".into(),
        config.display().to_string(),
    ]
    .iter()
    .map(|argument| format!("        <string>{}</string>\n", escape_xml(argument)))
    .collect::<String>();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>{out}</string>
    <key>StandardErrorPath</key>
    <string>{err}</string>
</dict>
</plist>
"#,
        out = escape_xml(&logs.join("xshell-auditd.out.log").display().to_string()),
        err = escape_xml(&logs.join("xshell-auditd.err.log").display().to_string()),
    )
}

/// The systemd user unit, its arguments quoted as systemd reads them.
fn unit(auditd: &Path, config: &Path) -> String {
    let quote = |path: &Path| {
        format!(
            "\"{}\"",
            path.display()
                .to_string()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%")
                .replace('$', "$$")
        )
    };
    format!(
        "[Unit]\n\
         Description=xshell audit service\n\
         Documentation=https://github.com/rdevaul/xshell\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={} --config {}\n\
         Restart=always\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        quote(auditd),
        quote(config)
    )
}

fn run(program: &str, arguments: &[&str], tolerate: bool) -> Result<()> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    if output.status.success() || tolerate {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    bail!(
        "{program} {} failed: {}",
        arguments.join(" "),
        text.trim().lines().last().unwrap_or("no output")
    )
}

/// Install and start the service, replacing any earlier one.
fn start_service(auditd: &Path, config: &Path, logs: &Path) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    if cfg!(target_os = "macos") {
        let agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&agents)?;
        let path = agents.join(format!("{LABEL}.plist"));
        fs::write(&path, plist(auditd, config, logs))
            .with_context(|| format!("cannot write {}", path.display()))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let domain = format!("gui/{uid}");
        let target = format!("{domain}/{LABEL}");
        run("launchctl", &["bootout", &target], true)?;
        run(
            "launchctl",
            &["bootstrap", &domain, &path.display().to_string()],
            false,
        )?;
        run("launchctl", &["kickstart", &target], false)
    } else if cfg!(target_os = "linux") {
        let units = home.join(".config/systemd/user");
        fs::create_dir_all(&units)?;
        let path = units.join(UNIT);
        fs::write(&path, unit(auditd, config))
            .with_context(|| format!("cannot write {}", path.display()))?;
        run("systemctl", &["--user", "daemon-reload"], false)?;
        run("systemctl", &["--user", "enable", UNIT], false)?;
        run("systemctl", &["--user", "restart", UNIT], false)
    } else {
        bail!("//audit on runs the audit service under launchd or systemd; start it by hand here")
    }
}

/// Whether the service answers: open and close an audit log.
fn answers(auditd: &Path, config: &Path) -> bool {
    Command::new(auditd)
        .arg("--config")
        .arg(config)
        .arg("--probe")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Turn auditing on for the configuration at `config_path`: the `[audit]`
/// table, the service, and a probe that it answers.
pub(crate) fn turn_on(config_path: &Path) -> Result<Paths> {
    let auditd = find("xshell-auditd").context(
        "xshell-auditd is not installed; run ./scripts/install.sh in the xshell checkout",
    )?;
    let paths = paths()?;
    private_directory(&paths.base)?;
    private_directory(&paths.directory)?;
    let source = fs::read_to_string(config_path).unwrap_or_default();
    let quote = |path: &Path| format!("{:?}", path.display().to_string());
    let text = crate::splash::save::set_table_keys(
        &source,
        "audit",
        &[
            ("enabled", "true".into()),
            // Without the trail, nothing runs: a stopped service cannot be
            // used to act unrecorded.
            ("required", "true".into()),
            ("socket", quote(&paths.socket)),
            ("directory", quote(&paths.directory)),
        ],
    );
    crate::splash::save::replace_checked(config_path, &text)?;
    start_service(&auditd, config_path, &paths.base)?;
    for _ in 0..40 {
        if answers(&auditd, config_path) {
            return Ok(paths);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    bail!(
        "xshell-auditd was started but does not answer on {}; its log is in {}",
        paths.socket.display(),
        paths.base.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_runs_the_daemon_with_this_configuration() {
        let text = plist(
            Path::new("/bin/xshell-auditd"),
            Path::new("/Users/a b/config & co.toml"),
            Path::new("/tmp/logs"),
        );
        assert!(text.contains("<string>com.xshell.xshell-auditd</string>"));
        assert!(text.contains("<string>/Users/a b/config &amp; co.toml</string>"));
        let text = unit(
            Path::new("/bin/xshell-auditd"),
            Path::new("/home/a/100%.toml"),
        );
        assert!(text.contains("ExecStart=\"/bin/xshell-auditd\" --config \"/home/a/100%%.toml\""));
    }
}
