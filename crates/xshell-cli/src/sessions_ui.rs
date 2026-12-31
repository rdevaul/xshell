//! Named-session commands: `//new`, `//switch`, `//connect`, `//sessions`, and audit of logical attach/detach.

use crate::audit::AuditRuntime;
use crate::completion::XshellHelper;
use crate::config::{ActiveModel, XshellConfig};
use crate::model::*;
use crate::session::SessionRuntime;
use anyhow::{Context, Result, bail};
use rustyline::Editor;
use rustyline::history::DefaultHistory;
use std::path::PathBuf;
use xshell_adapters::AgentAdapter;
use xshell_audit::AuditEvent;
use xshell_core::ChatMessage;
use xshell_session::{PersistenceMode, SessionSnapshot, Visibility};

pub(crate) fn session_label(sessions: &SessionRuntime) -> String {
    sessions.active().map_or_else(
        || "local:standalone".into(),
        |session| format!("{}:{}", sessions.display_host_alias(session), session.name),
    )
}

pub(crate) fn audit_logical_session_attached(
    audit: &mut AuditRuntime,
    sessions: &SessionRuntime,
    action: &str,
) -> Result<()> {
    let Some(session) = sessions.active() else {
        return Ok(());
    };
    audit.append(AuditEvent::LogicalSessionAttached {
        action: action.into(),
        session_id: session.id.clone(),
        name: session.name.clone(),
        host_id: session.host_id.clone(),
        host_alias: session.host_alias.clone(),
        user: session.user.clone(),
        // The CLI does not run terminal jobs; xshelld records the policy.
        terminal_stream: None,
    })
}

pub(crate) fn audit_logical_session_detached(
    audit: &mut AuditRuntime,
    session: Option<&xshell_session::SessionDescriptor>,
    action: &str,
) -> Result<()> {
    let Some(session) = session else {
        return Ok(());
    };
    audit.append(AuditEvent::LogicalSessionDetached {
        action: action.into(),
        session_id: session.id.clone(),
        name: session.name.clone(),
    })
}

pub(crate) fn restore_session_state(
    snapshot: SessionSnapshot,
    active_model: &mut ActiveModel,
    cwd: &mut PathBuf,
    history: &mut Vec<ChatMessage>,
    default_system_prompt: &str,
) -> Result<()> {
    let mut restored_model = ActiveModel::from_session_binding(snapshot.descriptor.model)?;
    // The binding is the session host's: it may be sent back to that host,
    // never to another (see `XshellConfig::model_for_host`).
    restored_model.origin_host_id = Some(snapshot.descriptor.host_id);
    *active_model = restored_model;
    // The active working directory may be on another host. Its daemon validates
    // the path; a controller must not try to resolve it against its local filesystem.
    *cwd = snapshot.descriptor.cwd;
    *history = snapshot.history;
    if history.is_empty() {
        history.push(ChatMessage::system(default_system_prompt));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn switch_session(
    selector: &str,
    sessions: &mut SessionRuntime,
    active_model: &mut ActiveModel,
    agent: &mut Box<dyn AgentAdapter>,
    cwd: &mut PathBuf,
    history: &mut Vec<ChatMessage>,
    default_system_prompt: &str,
    editor: &mut Editor<XshellHelper, DefaultHistory>,
) -> Result<()> {
    sessions.sync(active_model, cwd, history)?;
    let snapshot = sessions.switch(selector)?;
    restore_session_state(snapshot, active_model, cwd, history, default_system_prompt)?;
    *agent = build_adapter(active_model, false)?;
    if let Some(helper) = editor.helper_mut() {
        helper.set_cwd(cwd.clone());
    }
    println!("switched to {}", session_label(sessions));
    Ok(())
}

pub(crate) struct NewSessionOptions {
    pub(crate) name: String,
    pub(crate) profile: Option<String>,
    pub(crate) persistence: PersistenceMode,
    pub(crate) visibility: Visibility,
}

pub(crate) struct ConnectOptions {
    pub(crate) destination: String,
    pub(crate) session: Option<String>,
}

pub(crate) fn parse_connect_options(args: &[String]) -> Result<ConnectOptions> {
    let Some(destination) = args.first() else {
        bail!("usage: //connect SSH_DESTINATION [--session NAME]");
    };
    let mut session = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--session" => {
                index += 1;
                session = Some(
                    args.get(index)
                        .context("--session requires a session name")?
                        .clone(),
                );
            }
            argument => bail!("unknown //connect option {argument:?}"),
        }
        index += 1;
    }
    Ok(ConnectOptions {
        destination: destination.clone(),
        session,
    })
}

pub(crate) fn parse_new_session_options(args: &[String]) -> Result<NewSessionOptions> {
    let Some(name) = args.first() else {
        bail!(
            "usage: //new NAME [--model PROFILE] [--ephemeral|--daemon|--durable] \
[--host-only|--fabric]"
        );
    };
    let mut options = NewSessionOptions {
        name: name.clone(),
        profile: None,
        persistence: PersistenceMode::Daemon,
        visibility: Visibility::Fabric,
    };
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--model" => {
                index += 1;
                options.profile = Some(
                    args.get(index)
                        .context("--model requires a profile name")?
                        .clone(),
                );
            }
            "--ephemeral" => options.persistence = PersistenceMode::Ephemeral,
            "--daemon" => options.persistence = PersistenceMode::Daemon,
            "--durable" => options.persistence = PersistenceMode::Durable,
            "--host-only" => options.visibility = Visibility::HostOnly,
            "--fabric" => options.visibility = Visibility::Fabric,
            argument => bail!("unknown //new option {argument:?}"),
        }
        index += 1;
    }
    Ok(options)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn create_session(
    args: Vec<String>,
    config: &XshellConfig,
    sessions: &mut SessionRuntime,
    active_model: &mut ActiveModel,
    agent: &mut Box<dyn AgentAdapter>,
    cwd: &mut PathBuf,
    history: &mut Vec<ChatMessage>,
    system_prompt: &str,
    editor: &mut Editor<XshellHelper, DefaultHistory>,
    startup_model: &ActiveModel,
) -> Result<()> {
    let options = parse_new_session_options(&args)?;
    sessions.sync(active_model, cwd, history)?;
    let new_model = match options.profile.as_deref() {
        Some(profile) => config.resolve_profile(profile)?,
        None => config.model_for_host(active_model, sessions.connected_host_id(), startup_model)?,
    };
    let new_history = vec![ChatMessage::system(system_prompt)];
    let snapshot = sessions.create(
        options.name,
        &new_model,
        cwd,
        new_history,
        options.persistence,
        options.visibility,
    )?;
    restore_session_state(snapshot, active_model, cwd, history, system_prompt)?;
    *agent = build_adapter(active_model, false)?;
    if let Some(helper) = editor.helper_mut() {
        helper.set_cwd(cwd.clone());
    }
    println!("created and attached {}", session_label(sessions));
    Ok(())
}

/// A session name from what a person typed: spaces become `-`, and
/// characters a name cannot hold are dropped.
pub(crate) fn session_name(typed: &str) -> String {
    typed
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .take(64)
        .collect()
}

/// `//name NAME`: rename the current session.
pub(crate) fn name_session(sessions: &mut SessionRuntime, args: &[String]) -> Result<()> {
    if !sessions.enabled() {
        bail!("sessions are off, so there is nothing to name");
    }
    if args.is_empty() {
        bail!("usage: //name NAME");
    }
    let current = sessions
        .active()
        .map(|session| session.name.clone())
        .unwrap_or_default();
    let name = session_name(&args.join(" "));
    if name.is_empty() {
        bail!("a session name needs letters or digits");
    }
    sessions.rename(name.clone())?;
    println!("{current} is now {name}");
    Ok(())
}

pub(crate) fn print_sessions(sessions: &mut SessionRuntime) -> Result<()> {
    let active_id = sessions.active().map(|session| session.id.clone());
    let catalog = sessions.list()?;
    if catalog.is_empty() {
        println!("no sessions on connected hosts");
        return Ok(());
    }
    for session in catalog {
        let marker = if active_id.as_deref() == Some(session.id.as_str()) {
            "*"
        } else {
            " "
        };
        println!(
            "{marker} {}/{}:{} — {} — {} / {} — {:?}, {:?}, {:?}",
            session.host_alias,
            session.user,
            session.name,
            session_activity_label(&session.activity),
            session.model.profile_name.as_deref().unwrap_or("custom"),
            session.model.model,
            session.status,
            session.persistence,
            session.visibility
        );
    }
    Ok(())
}

pub(crate) fn session_activity_label(activity: &xshell_session::SessionActivity) -> String {
    match activity {
        xshell_session::SessionActivity::Idle => "prompt".into(),
        xshell_session::SessionActivity::AgentTurn { phase, .. } => match phase {
            xshell_session::AgentTurnPhase::Running => "agent running".into(),
            xshell_session::AgentTurnPhase::WaitingApproval => "agent waiting for approval".into(),
            xshell_session::AgentTurnPhase::Stopping => "agent stopping".into(),
        },
        xshell_session::SessionActivity::InteractiveProcess { command, attached } => {
            let focus = if *attached { "attached" } else { "detached" };
            let command = bounded_label(&xshell_view::escape_for_prompt(command), 96);
            format!("interactive ({focus}): {command}")
        }
    }
}

fn bounded_label(value: &str, max_chars: usize) -> String {
    let mut characters = value.chars();
    let prefix = characters.by_ref().take(max_chars).collect::<String>();
    if characters.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

pub(crate) fn refresh_session_completions(
    sessions: &mut SessionRuntime,
    editor: &mut Editor<XshellHelper, DefaultHistory>,
) {
    let Ok(names) = sessions.session_names() else {
        return;
    };
    if let Some(helper) = editor.helper_mut() {
        helper.set_session_names(names);
    }
}

pub(crate) fn refresh_shell_completions(
    sessions: &SessionRuntime,
    editor: &mut Editor<XshellHelper, DefaultHistory>,
) {
    let remote = match sessions.remote_completion_client() {
        Ok(remote) => remote,
        Err(error) => {
            eprintln!(
                "xshell: remote shell completion unavailable: {}",
                crate::util::shown(&error)
            );
            if let Some(helper) = editor.helper_mut() {
                helper.set_remote_shell_completion(None);
                helper.set_shell_completion_enabled(false);
            }
            return;
        }
    };
    if let Some(helper) = editor.helper_mut() {
        helper.set_remote_shell_completion(remote);
        helper.set_shell_completion_enabled(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_session_names_are_normalised() {
        assert_eq!(session_name("my project"), "my-project");
        assert_eq!(session_name("  bees & wasps!  "), "bees-wasps");
        assert_eq!(session_name("ok_name-2"), "ok_name-2");
        assert_eq!(session_name("???"), "");
    }

    #[test]
    fn parses_new_session_lifecycle_visibility_and_model() {
        let args = vec![
            "robot".into(),
            "--durable".into(),
            "--host-only".into(),
            "--model".into(),
            "local-qwen".into(),
        ];
        let options = parse_new_session_options(&args).unwrap();
        assert_eq!(options.name, "robot");
        assert_eq!(options.profile.as_deref(), Some("local-qwen"));
        assert_eq!(options.persistence, PersistenceMode::Durable);
        assert_eq!(options.visibility, Visibility::HostOnly);
    }

    #[test]
    fn f23_a_restored_binding_remembers_the_host_that_supplied_it() {
        let config: XshellConfig =
            toml::from_str("[models.local]\nprovider = \"ollama\"\nmodel = \"qwen3:8b\"\n")
                .unwrap();
        let local = config.resolve_profile("local").unwrap();
        let mut binding = local.to_session_binding();
        binding.base_url = "https://host-a.example".into();
        let snapshot = SessionSnapshot {
            descriptor: xshell_session::SessionDescriptor {
                id: "s1".into(),
                name: "work".into(),
                host_id: "host-a".into(),
                host_alias: "a".into(),
                user: "user".into(),
                model: binding,
                cwd: PathBuf::from("/"),
                persistence: PersistenceMode::Daemon,
                visibility: Visibility::Fabric,
                access_mode: xshell_session::AccessMode::SingleUser,
                status: xshell_session::SessionStatus::Attached,
                activity: Default::default(),
                attached_clients: 1,
                created_at_unix_ms: 0,
                last_active_at_unix_ms: 0,
                tools: Default::default(),
                shell: Default::default(),
                skills: Vec::new(),
            },
            history: Vec::new(),
        };
        let mut active = local.clone();
        let (mut cwd, mut history) = (PathBuf::new(), Vec::new());
        restore_session_state(snapshot, &mut active, &mut cwd, &mut history, "system").unwrap();
        assert_eq!(active.origin_host_id.as_deref(), Some("host-a"));
        // //connect and //new to another host start from the local profile.
        let carried = config
            .model_for_host(&active, Some("host-b"), &local)
            .unwrap();
        assert_eq!(carried, local);
    }

    #[test]
    fn parses_ssh_connection_destination_and_session() {
        let args = vec!["rich@mini.local".into(), "--session".into(), "cad".into()];
        let options = parse_connect_options(&args).unwrap();
        assert_eq!(options.destination, "rich@mini.local");
        assert_eq!(options.session.as_deref(), Some("cad"));
        assert!(parse_connect_options(&[]).is_err());
    }

    #[test]
    fn interactive_activity_labels_are_safe_and_bounded() {
        let label = session_activity_label(&xshell_session::SessionActivity::InteractiveProcess {
            command: format!("\u{1b}]0;hidden\u{7}{}", "x".repeat(200)),
            attached: false,
        });
        assert!(!label.contains('\u{1b}'));
        assert!(label.ends_with('…'));
        assert!(label.chars().count() < 130);
    }
}
