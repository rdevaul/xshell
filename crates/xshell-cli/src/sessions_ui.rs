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
    // A session made before the guide was turned on (or before it existed)
    // keeps the prompt it was made with; it gets this xshell's, guide and
    // all, so its agent knows where it runs.
    if default_system_prompt.contains(crate::config::GUIDE_MARK)
        && let Some(first) = history.first_mut()
        && first.role == xshell_core::MessageRole::System
        && !first.content.contains(crate::config::GUIDE_MARK)
    {
        *first = ChatMessage::system(default_system_prompt);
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

/// `chat-1`, `chat-2`, …: the first that is not taken.
pub(crate) fn next_chat_name(taken: &[String]) -> String {
    (1..)
        .map(|n| format!("chat-{n}"))
        .find(|name| !taken.contains(name))
        .unwrap_or_else(|| "chat".into())
}

/// //new's options. Without NAME, `name` is empty: the caller picks one and
/// asks for a better one.
pub(crate) fn parse_new_session_options(args: &[String]) -> Result<NewSessionOptions> {
    let named = args.first().filter(|first| !first.starts_with("--"));
    let mut options = NewSessionOptions {
        name: named.cloned().unwrap_or_default(),
        profile: None,
        persistence: PersistenceMode::Daemon,
        visibility: Visibility::Fabric,
    };
    let mut index = usize::from(named.is_some());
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
    // Without the session service, //new still starts a fresh chat: the
    // conversation starts over in this process, with the model --model
    // names if it names one.
    if !sessions.enabled() {
        let profile = parse_new_session_options(&args)?.profile;
        if let Some(profile) = profile {
            *active_model = config.resolve_profile(&profile)?;
            *agent = build_adapter(active_model, false)?;
        }
        *history = vec![ChatMessage::system(system_prompt)];
        println!(
            "new chat · sessions are off, so it lasts until xshell exits (xshell setup turns them on)"
        );
        return Ok(());
    }
    let mut options = parse_new_session_options(&args)?;
    sessions.sync(active_model, cwd, history)?;
    // No name given: start under the next free chat-N, then ask for one.
    let unnamed = options.name.is_empty();
    if unnamed {
        options.name = next_chat_name(&sessions.names());
    }
    let new_model = match options.profile.as_deref() {
        Some(profile) => config.resolve_profile(profile)?,
        None => config.model_for_host(active_model, sessions.connected_host_id(), startup_model)?,
    };
    let new_history = vec![ChatMessage::system(system_prompt)];
    let snapshot = sessions.create(
        options.name.clone(),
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
    if unnamed {
        ask_session_name(sessions, &options.name);
    } else {
        println!("created and attached {}", session_label(sessions));
    }
    Ok(())
}

/// Ask for a name for the session just created as `current`, in gold with
/// the waiting animation; ⏎ on nothing (or esc) keeps `current`.
pub(crate) fn ask_session_name(sessions: &mut SessionRuntime, current: &str) {
    loop {
        let Some(typed) = crate::chat::ask("name this session", &format!("⏎ keeps {current}"))
        else {
            crate::chat::notice(&format!("new session {current} · //name renames it"));
            return;
        };
        let name = session_name(&typed);
        if name.is_empty() || name == current {
            crate::chat::notice(&format!("new session {current} · //name renames it"));
            return;
        }
        match sessions.rename(name.clone()) {
            Ok(_) => {
                crate::chat::notice(&format!("new session {name}"));
                return;
            }
            Err(error) => crate::chat::notice(&crate::util::shown(&error)),
        }
    }
}

/// `//name NAME`, or `//name` alone to be asked.
pub(crate) fn name_session(sessions: &mut SessionRuntime, args: &[String]) -> Result<()> {
    if !sessions.enabled() {
        bail!("sessions are off, so there is nothing to name; xshell setup turns them on");
    }
    let current = sessions
        .active()
        .map(|session| session.name.clone())
        .unwrap_or_default();
    if args.is_empty() {
        ask_session_name(sessions, &current);
        return Ok(());
    }
    let name = session_name(&args.join(" "));
    if name.is_empty() {
        bail!("a session name needs letters or digits");
    }
    sessions.rename(name.clone())?;
    crate::chat::notice(&format!("{current} is now {name}"));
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
                recap: None,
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

#[cfg(test)]
mod naming_tests {
    use super::*;

    #[test]
    fn typed_names_become_session_names() {
        assert_eq!(session_name("my project"), "my-project");
        assert_eq!(session_name("  bees & wasps!  "), "bees-wasps");
        assert_eq!(session_name("ok_name-2"), "ok_name-2");
        assert_eq!(session_name("???"), "");
    }

    #[test]
    fn new_chats_take_the_first_free_number() {
        assert_eq!(next_chat_name(&[]), "chat-1");
        assert_eq!(
            next_chat_name(&["default".into(), "chat-1".into(), "chat-3".into()]),
            "chat-2"
        );
    }

    #[test]
    fn new_takes_a_name_or_none() {
        let words = |text: &str| {
            text.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(parse_new_session_options(&[]).unwrap().name, "");
        assert_eq!(
            parse_new_session_options(&words("bees")).unwrap().name,
            "bees"
        );
        let unnamed = parse_new_session_options(&words("--model rexl3")).unwrap();
        assert_eq!(
            (unnamed.name.as_str(), unnamed.profile.as_deref()),
            ("", Some("rexl3"))
        );
    }
}

/// The session picker: every session on the connected hosts, the current
/// one first chosen, and a new session at the end. The answer is the
/// command it stands for: //switch to it, //resume for the current one
/// (anything left running in it), or //new.
pub(crate) fn pick_session(
    sessions: &mut SessionRuntime,
) -> Result<Option<xshell_core::InputRoute>> {
    use xshell_core::{ControlCommand, InputRoute};
    let current = sessions.active().map(|session| session.id.clone());
    let catalog = sessions.list()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let mut items: Vec<crate::picker::Item> = catalog
        .iter()
        .map(|session| {
            let here = current.as_deref() == Some(session.id.as_str());
            let (state, tone) = session_state(session, here, now);
            // The recap when there is one: its words in bold, then the
            // sentence. Otherwise the model and host.
            let (bold, detail) = match &session.recap {
                Some(recap) => (format!("{}.", recap.title), format!(" {}", recap.summary)),
                None => (
                    String::new(),
                    format!("{} · {}", session.model.model, session.host_alias),
                ),
            };
            crate::picker::Item {
                label: session.name.clone(),
                state,
                tone,
                bold,
                detail,
            }
        })
        .collect();
    items.push(crate::picker::Item {
        label: "+ new session".into(),
        detail: "asks for a name".into(),
        ..crate::picker::Item::default()
    });
    let start = catalog
        .iter()
        .position(|session| current.as_deref() == Some(session.id.as_str()))
        .unwrap_or(0);
    let count = catalog.len();
    let Some(chosen) = crate::picker::pick(
        "sessions",
        &format!(
            "{count} on {}",
            if count == 1 {
                "this host"
            } else {
                "connected hosts"
            }
        ),
        &items,
        start,
    ) else {
        return Ok(None);
    };
    Ok(Some(match catalog.get(chosen) {
        None => InputRoute::Control(ControlCommand::New(Vec::new())),
        Some(session) if current.as_deref() == Some(session.id.as_str()) => {
            InputRoute::Control(ControlCommand::Resume(Vec::new()))
        }
        Some(session) => InputRoute::Control(ControlCommand::Switch(vec![session.id.clone()])),
    }))
}

/// A session's state for the picker: `current` in red for the one this
/// xshell is in, `running` or `waiting` (gold) for a turn, `program` for an
/// interactive process, else how long it has been idle.
pub(crate) fn session_state(
    session: &xshell_session::SessionDescriptor,
    here: bool,
    now_ms: u64,
) -> (String, crate::picker::Tone) {
    use crate::picker::Tone;
    if here {
        return ("current".into(), Tone::Red);
    }
    match &session.activity {
        xshell_session::SessionActivity::AgentTurn { phase, .. } => match phase {
            xshell_session::AgentTurnPhase::WaitingApproval => ("waiting".into(), Tone::Gold),
            _ => ("running".into(), Tone::Grey),
        },
        xshell_session::SessionActivity::InteractiveProcess { .. } => {
            ("program".into(), Tone::Grey)
        }
        xshell_session::SessionActivity::Idle => {
            let seconds = now_ms.saturating_sub(session.last_active_at_unix_ms) / 1000;
            let idle = match seconds {
                0..60 => "idle".to_owned(),
                60..3600 => format!("idle {}m", seconds / 60),
                3600..86_400 => format!("idle {}h", seconds / 3600),
                _ => format!("idle {}d", seconds / 86_400),
            };
            (idle, Tone::Grey)
        }
    }
}

/// The session picker with sessions off: this chat, and a new one in its
/// place.
pub(crate) fn pick_local_session() -> Option<xshell_core::InputRoute> {
    use xshell_core::{ControlCommand, InputRoute};
    let items = vec![
        crate::picker::Item {
            label: "this chat".into(),
            state: "current".into(),
            tone: crate::picker::Tone::Red,
            detail: "sessions are off · xshell setup turns them on".into(),
            ..crate::picker::Item::default()
        },
        crate::picker::Item {
            label: "+ new chat".into(),
            detail: "starts over here".into(),
            ..crate::picker::Item::default()
        },
    ];
    match crate::picker::pick("sessions", "1 local chat", &items, 0)? {
        1 => Some(InputRoute::Control(ControlCommand::New(Vec::new()))),
        _ => None,
    }
}

/// The model picker: every profile in the configuration, the one in use
/// marked current in red. Choosing another is //model NAME.
pub(crate) fn pick_model(
    config: &crate::config::XshellConfig,
    active: &crate::config::ActiveModel,
) -> Option<xshell_core::InputRoute> {
    use xshell_core::{ControlCommand, InputRoute};
    let names: Vec<&String> = config.models.keys().collect();
    let current = active.profile_name.as_deref();
    let items: Vec<crate::picker::Item> = config
        .models
        .iter()
        .map(|(name, profile)| {
            let here = current == Some(name.as_str());
            let host = profile
                .base_url
                .as_deref()
                .map(|url| {
                    url.trim_start_matches("https://")
                        .trim_start_matches("http://")
                        .split('/')
                        .next()
                        .unwrap_or("")
                        .to_owned()
                })
                .unwrap_or_default();
            crate::picker::Item {
                label: name.clone(),
                state: if here {
                    "current".into()
                } else {
                    String::new()
                },
                tone: if here {
                    crate::picker::Tone::Red
                } else {
                    crate::picker::Tone::Grey
                },
                bold: profile.model.clone(),
                detail: format!(" · {} · {host}", profile.provider.as_str()),
            }
        })
        .collect();
    if items.is_empty() {
        eprintln!("xshell: no model profiles are configured; xshell setup adds one");
        return None;
    }
    let start = names
        .iter()
        .position(|name| Some(name.as_str()) == current)
        .unwrap_or(0);
    let count = items.len();
    let chosen = crate::picker::pick(
        "models",
        &format!("{count} configured · choosing one starts a fresh conversation"),
        &items,
        start,
    )?;
    let name = names.get(chosen)?;
    (Some(name.as_str()) != current)
        .then(|| InputRoute::Control(ControlCommand::Model(vec![(*name).clone()])))
}
