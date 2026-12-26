//! `xshell skills`: install, list, check and remove the session host's
//! signed skills (docs/signed-skills.md §5.1).
//!
//! The daemon owns the store; these commands ask it. They work only on the
//! session host itself, never through the SSH proxy.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use xshell_session::SessionClient;
use xshell_skills::{Candidate, Listed, PinCheck, SkillSummary};
use xshell_view::sanitize_terminal_text;

use crate::config::XshellConfig;

#[derive(Debug, clap::Args)]
pub struct SkillsArgs {
    /// The session daemon's socket, for a daemon that is not the one this
    /// configuration names (such as one a gateway embeds).
    #[arg(long, global = true, env = "XSHELL_SOCKET")]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: SkillsCommand,
}

#[derive(Debug, clap::Subcommand)]
enum SkillsCommand {
    /// Check the signed skill in DIR, show who signed it and what it holds,
    /// and install it for new sessions.
    Install {
        dir: PathBuf,
        /// Install without asking.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Trust this skill's signer for its name from now on, in place of
        /// the signer it was first installed from.
        #[arg(long)]
        replace_signer: bool,
    },
    /// The installed skills.
    List,
    /// One skill's versions in detail.
    Show { name: String },
    /// Check installed skills against their signatures and hashes.
    Verify { name: Option<String> },
    /// Remove a skill, or one version of it.
    Remove {
        name: String,
        /// A manifest hash, or a prefix of one, as `list` shows it.
        version: Option<String>,
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

/// Run a `skills` command and return the process's exit code.
pub fn run(config_path: Option<&Path>, args: SkillsArgs) -> Result<i32> {
    let mut client = connect(config_path, args.socket)?;
    match args.command {
        SkillsCommand::Install {
            dir,
            yes,
            replace_signer,
        } => install(&mut client, &dir, yes, replace_signer),
        SkillsCommand::List => {
            let skills = client.skill_list()?;
            if skills.is_empty() {
                println!("No skills are installed.");
            }
            for skill in &skills {
                println!("{}", list_line(skill));
            }
            Ok(0)
        }
        SkillsCommand::Show { name } => {
            let versions: Vec<Listed> = client
                .skill_list()?
                .into_iter()
                .filter(|skill| skill.name == name)
                .collect();
            if versions.is_empty() {
                bail!("skill {name} is not installed");
            }
            for (index, version) in versions.iter().enumerate() {
                if index > 0 {
                    println!();
                }
                println!(
                    "{} {}{}",
                    version.name,
                    version.manifest_sha256,
                    if version.current { " (current)" } else { "" }
                );
                match &version.status {
                    Ok(skill) => print!("{}", describe(skill)),
                    Err(problem) => println!("  cannot be used: {}", clean(problem)),
                }
            }
            Ok(0)
        }
        SkillsCommand::Verify { name } => {
            let checked = client.skill_verify(name)?;
            if checked.is_empty() {
                println!("No skills are installed.");
            }
            let mut failed = false;
            for each in &checked {
                let label = format!(
                    "{} {}{}",
                    each.name,
                    short(&each.manifest_sha256),
                    if each.current { " (current)" } else { "" }
                );
                match &each.problem {
                    None => println!("ok      {label}"),
                    Some(problem) => {
                        failed = true;
                        println!("FAILED  {label}: {}", clean(problem));
                    }
                }
            }
            Ok(i32::from(failed))
        }
        SkillsCommand::Remove { name, version, yes } => {
            let what = match &version {
                Some(version) => format!("version {version} of skill {name}"),
                None => format!("skill {name}, every version, and its signer pin"),
            };
            if !yes && !confirm(&format!("Remove {what}?"))? {
                println!("Nothing was removed.");
                return Ok(1);
            }
            for hash in client.skill_remove(name.clone(), version)? {
                println!("Removed {name} {}", short(&hash));
            }
            Ok(0)
        }
    }
}

fn connect(config_path: Option<&Path>, socket: Option<PathBuf>) -> Result<SessionClient> {
    let socket = match socket {
        Some(socket) => socket,
        None => {
            let (config, _) = XshellConfig::load(config_path)?;
            config.session_fabric.resolved_socket().context(
                "HOME and XDG_STATE_HOME are not set; configure session_fabric.socket or pass \
                 --socket",
            )?
        }
    };
    SessionClient::connect(&socket, env!("CARGO_PKG_VERSION"))
}

fn install(client: &mut SessionClient, dir: &Path, yes: bool, replace_signer: bool) -> Result<i32> {
    // The daemon resolves no relative path; this process says what it means.
    let dir = dir
        .canonicalize()
        .with_context(|| format!("cannot use skill directory {}", dir.display()))?;
    let candidate = client.skill_inspect(dir.clone())?;
    print!("{}", describe_candidate(&candidate));
    if let PinCheck::Differs { pinned } = &candidate.pin
        && !replace_signer
    {
        bail!(
            "{} is pinned to the key {pinned}, which signed it first. If you mean to trust {} \
             for it from now on, run this again with --replace-signer",
            candidate.skill.name,
            clean(&candidate.skill.signer)
        );
    }
    if candidate.current.as_deref() == Some(candidate.skill.manifest_sha256.as_str()) {
        println!("This version is already installed and current.");
        return Ok(0);
    }
    if !yes && !confirm("Install it?")? {
        println!("Nothing was installed.");
        return Ok(1);
    }
    let skill = client.skill_install(
        dir,
        Some(candidate.skill.manifest_sha256.clone()),
        replace_signer,
    )?;
    println!(
        "Installed {} {} ({}). New sessions that ask for it get this version.",
        skill.name,
        clean(&skill.version),
        short(&skill.manifest_sha256)
    );
    Ok(0)
}

fn describe_candidate(candidate: &Candidate) -> String {
    let skill = &candidate.skill;
    let mut text = format!(
        "{} {} ({})\n",
        skill.name,
        clean(&skill.version),
        short(&skill.manifest_sha256)
    );
    text.push_str(&describe(skill));
    text.push_str(match &candidate.pin {
        PinCheck::New => {
            "  This is the first skill of this name: it will be pinned to this signer.\n"
        }
        PinCheck::Matches => "  Signed by the key this name is pinned to.\n",
        PinCheck::Differs { .. } => "  WARNING: this name is pinned to another signer's key.\n",
    });
    if let Some(current) = &candidate.current
        && *current != skill.manifest_sha256
    {
        text.push_str(&format!(
            "  It replaces the current version {} for new sessions.\n",
            short(current)
        ));
    }
    text.push_str(
        "  A signature says who published a skill and that it is unchanged, not that it is \
         safe to follow or run.\n",
    );
    text
}

fn describe(skill: &SkillSummary) -> String {
    let mut text = format!(
        "  {}\n  Signed by {} ({})\n  {} files, {} bytes\n",
        clean(&skill.description),
        clean(&skill.signer),
        skill.fingerprint,
        skill.files,
        skill.bytes
    );
    if skill.is_instruction_only() {
        text.push_str("  Instructions only: no scripts.\n");
    } else {
        text.push_str(&format!(
            "  Scripts an agent may be asked to run: {}\n",
            clean(&skill.scripts.join(", "))
        ));
        let requires = &skill.requires;
        text.push_str(&format!(
            "  Needs from a contained shell: network {:?}",
            requires.network
        ));
        if !requires.secrets.is_empty() {
            text.push_str(&format!(
                ", secrets {}",
                clean(&requires.secrets.join(", "))
            ));
        }
        if !requires.read_only.is_empty() {
            text.push_str(&format!(
                ", read access to {}",
                clean(&requires.read_only.join(", "))
            ));
        }
        text.push('\n');
    }
    text
}

fn list_line(skill: &Listed) -> String {
    let current = if skill.current { "*" } else { " " };
    match &skill.status {
        Ok(summary) => format!(
            "{current} {:<24} {:<12} {}  {}{}",
            skill.name,
            clean(&summary.version),
            short(&skill.manifest_sha256),
            clean(&summary.signer),
            if summary.is_instruction_only() {
                ""
            } else {
                "  (scripts)"
            }
        ),
        Err(problem) => format!(
            "{current} {:<24} {:<12} {}  cannot be used: {}",
            skill.name,
            "?",
            short(&skill.manifest_sha256),
            clean(problem)
        ),
    }
}

/// The first 12 characters of a manifest hash, as `remove` accepts it.
fn short(hash: &str) -> &str {
    &hash[..hash.len().min(12)]
}

/// Text from a manifest or the daemon, without terminal control sequences.
fn clean(text: &str) -> String {
    sanitize_terminal_text(text)
}

fn confirm(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!(
            "{question} Not asked: input is not a terminal. Pass --yes to proceed without asking"
        );
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}
