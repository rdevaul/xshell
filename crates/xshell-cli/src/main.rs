// xshell's own output keeps the chat screen's left margin: every
// `print!`, `println!`, `eprint!` and `eprintln!` in this crate goes through
// `chat::emit`, which knows whether the cursor is at a line start and puts
// the margin in there while the chat screen is drawn, and prints as usual
// otherwise. Defined before the modules so it covers all of them.
macro_rules! println {
    () => {
        $crate::chat::say("")
    };
    ($($arg:tt)*) => {
        $crate::chat::say(&format!($($arg)*))
    };
}

macro_rules! print {
    ($($arg:tt)*) => {
        $crate::chat::emit(&format!($($arg)*), false)
    };
}

macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::chat::emit(&format!($($arg)*), true)
    };
}

macro_rules! eprintln {
    () => {
        $crate::chat::say_err("")
    };
    ($($arg:tt)*) => {
        $crate::chat::say_err(&format!($($arg)*))
    };
}

mod approval_keys;
mod attach;
mod audit;
mod audit_setup;
mod backlog;
mod chat;
mod choices;
mod completion;
mod config;
mod control;
mod drafts;
mod glow;
mod headless;
mod live;
mod model;
mod picker;
mod pty_ui;
mod resize;
mod server_think;
mod session;
mod sessions_ui;
mod skills;
mod splash;

/// The welcome screen's hash, for the chat's thinking dot.
pub(crate) fn splash_hash(a: i32, b: i32) -> u32 {
    splash::hash(a, b, 0x51ed)
}
mod tools;
mod turn;
mod typo;
mod util;
mod view;

use anyhow::{Context, Result};
use audit::AuditRuntime;
use clap::Parser;
use completion::XshellHelper;
use config::{ModelOverrides, OutputMode, Provider, XshellConfig};
use control::*;
use model::*;
use pty_ui::*;
use rustyline::Editor;
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use session::SessionRuntime;
use sessions_ui::*;
use std::env;
use std::path::PathBuf;
use turn::*;
use util::*;
use view::*;
use xshell_audit::AuditEvent;
use xshell_core::{ChatMessage, ControlCommand, DEFAULT_SYSTEM_PROMPT, InputRoute, classify_input};
use xshell_execution::{ApprovalPolicy, TurnPolicy};
use xshell_session::TurnInput;
use xshell_view::{RenderOptions, ViewerRegistry};

#[derive(Debug, Parser)]
#[command(version, about = "An agent-first, network-aware interactive shell")]
struct Args {
    #[arg(long, global = true, env = "XSHELL_CONFIG")]
    config: Option<PathBuf>,

    #[arg(long, global = true, env = "XSHELL_PROFILE")]
    profile: Option<String>,

    #[arg(long, global = true, env = "XSHELL_PROVIDER", value_enum)]
    provider: Option<Provider>,

    #[arg(long, global = true, env = "XSHELL_MODEL")]
    model: Option<String>,

    #[arg(long, global = true, env = "XSHELL_BASE_URL")]
    base_url: Option<String>,

    #[arg(long, global = true, env = "XSHELL_API_KEY_ENV")]
    api_key_env: Option<String>,

    #[arg(long, global = true, env = "XSHELL_SYSTEM_PROMPT", default_value = DEFAULT_SYSTEM_PROMPT)]
    system_prompt: String,

    #[arg(long, global = true, env = "XSHELL_SESSION")]
    session: Option<String>,

    #[arg(long, global = true, default_value = ".")]
    cwd: PathBuf,

    #[arg(
        long,
        global = true,
        env = "XSHELL_LIMITS",
        help = "Turn limit profile: default, relaxed, or one defined under [agent.limit_profiles]"
    )]
    limits: Option<String>,

    #[arg(
        long,
        global = true,
        env = "XSHELL_APPROVAL_POLICY",
        help = "Approval policy file (always_allowed, allowed, denied); it can only restrict the session host's policy"
    )]
    approval_policy: Option<PathBuf>,

    #[arg(
        long = "approval",
        global = true,
        env = "XSHELL_APPROVAL",
        value_enum,
        help = "Approval policy: ask (prompt, default), auto (run all but writes to sensitive \
paths), auto-sensitive (run all), off (deny shell). Unset, [agent] approval in the \
configuration chooses"
    )]
    approval_choice: Option<ApprovalPolicy>,

    /// The policy in force: `approval_choice`, else the configuration's.
    #[arg(skip)]
    approval: ApprovalPolicy,

    #[arg(
        long,
        global = true,
        env = "XSHELL_APPROVE_SENSITIVE_WRITES",
        help = "With --approval auto, also run writes to sensitive paths (credentials, shell \
start-up files, git hooks) instead of prompting: the same as --approval auto-sensitive. A \
session daemon applies it only if its max_approval allows auto-sensitive"
    )]
    approve_sensitive_writes: bool,

    #[arg(
        long,
        env = "XSHELL_MARKDOWN",
        value_enum,
        help = "Agent Markdown rendering: auto, always, or never"
    )]
    markdown: Option<OutputMode>,

    #[arg(
        long,
        env = "XSHELL_COLOR",
        value_enum,
        help = "Rendered ANSI styling: auto, always, or never (NO_COLOR wins)"
    )]
    color: Option<OutputMode>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Run one agent turn without a terminal and report its outcome
    /// (see docs/headless.md).
    Run(headless::RunArgs),
    /// Follow a session's active turn to its end, or report its last turn.
    Wait(headless::JobArgs),
    /// Report a session's activity.
    Status(headless::JobArgs),
    /// Report a session's last finished turn (exit 7 while one is running).
    Result(headless::JobArgs),
    /// Cancel a session's active turn and report how it ended.
    Cancel(headless::JobArgs),
    /// Install, list, check and remove the session host's signed skills
    /// (see docs/signed-skills.md).
    Skills(skills::SkillsArgs),
    /// Open the welcome screen to check the model or add one, then start
    /// the shell (see docs/welcome-screen.md).
    Setup,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // What the runtime would print for a returned error, with
            // terminal control sequences removed: the text can quote a
            // remote daemon, a provider or a file name (F22).
            eprintln!(
                "Error: {}",
                xshell_view::sanitize_terminal_text(&format!("{error:?}"))
            );
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let mut args = Args::parse();
    if let Some(Command::Skills(skills)) = args
        .command
        .take_if(|command| matches!(command, Command::Skills(_)))
    {
        let config = args.config.clone();
        let code =
            tokio::task::spawn_blocking(move || skills::run(config.as_deref(), skills)).await??;
        std::process::exit(code);
    }
    // The welcome screen, before anything else is set up. It is skipped
    // when the command line already names the model to use.
    let setup = matches!(args.command, Some(Command::Setup));
    if setup {
        args.command = None;
    }
    let chose_model = args.provider.is_some() || args.model.is_some() || args.base_url.is_some();
    if args.command.is_none() && (setup || !chose_model) && splash::wanted(setup) {
        match splash::run(args.config.as_deref(), args.profile.as_deref(), setup)? {
            splash::Outcome::Quit => return Ok(()),
            splash::Outcome::Start(Some(session)) => args.session = Some(session),
            splash::Outcome::Start(None) => {}
        }
    }
    // The approval policy: the command line's or XSHELL_APPROVAL, else the
    // configuration's [agent] approval (the welcome screen's setup writes
    // it). A configuration that does not load is never read as "ask", which
    // would quietly replace a configured "off": the shell stops here, and a
    // headless command reports the error in its own output format, with its
    // usage exit code, before it runs anything.
    args.approval = match XshellConfig::load(args.config.as_deref()) {
        Ok((configured, _)) => configured.agent.approval(args.approval_choice),
        Err(_) if args.command.is_some() => args.approval_choice.unwrap_or_default(),
        Err(error) => return Err(error),
    };
    if args.approve_sensitive_writes {
        match args.approval {
            ApprovalPolicy::Auto | ApprovalPolicy::AutoSensitive => {
                args.approval = ApprovalPolicy::AutoSensitive;
            }
            other => {
                eprintln!(
                    "xshell: --approve-sensitive-writes needs --approval auto (the approval is {})",
                    clap::ValueEnum::to_possible_value(&other)
                        .map_or_else(String::new, |value| value.get_name().to_owned())
                );
                std::process::exit(2);
            }
        }
    }
    if let Some(command) = args.command.take() {
        let interrupted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        headless::watch_signals(std::sync::Arc::clone(&interrupted));
        let shared = headless::SharedOptions {
            config: args.config,
            profile: args.profile,
            provider: args.provider,
            model: args.model,
            base_url: args.base_url,
            api_key_env: args.api_key_env,
            system_prompt: args.system_prompt,
            session: args.session,
            cwd: args.cwd,
            approval: args.approval,
            limits: args.limits,
            approval_policy: args.approval_policy,
        };
        // Turn events are polled synchronously; keep that off the runtime's
        // worker so the signal watcher keeps running.
        let code = tokio::task::spawn_blocking(move || match command {
            Command::Run(run) => headless::run(shared, run, interrupted),
            Command::Wait(job) => {
                headless::job(headless::JobCommand::Wait, shared, job, interrupted)
            }
            Command::Status(job) => {
                headless::job(headless::JobCommand::Status, shared, job, interrupted)
            }
            Command::Result(job) => {
                headless::job(headless::JobCommand::Result, shared, job, interrupted)
            }
            Command::Cancel(job) => {
                headless::job(headless::JobCommand::Cancel, shared, job, interrupted)
            }
            Command::Skills(_) => unreachable!("skills commands are run above"),
            Command::Setup => unreachable!("setup is run above"),
        })
        .await?;
        std::process::exit(code);
    }
    let (mut model_config, config_path) = XshellConfig::load(args.config.as_deref())?;
    // The built-in guide to xshell, after the system prompt, when the
    // configuration asks for it.
    if model_config.agent.guide {
        args.system_prompt = config::with_guide(&args.system_prompt);
    }
    let render_options =
        RenderOptions::resolve(&model_config.rendering, args.markdown, args.color)?;
    let pty_escape = xshell_pty::parse_escape_prefix(&model_config.session_fabric.pty_escape)?;
    live::configure(model_config.agent.during_turn);
    if let Some(warning) = pty_escape_warning(&model_config.session_fabric.pty_escape, pty_escape) {
        eprintln!("{warning}");
    }
    // Approval and sensitive paths are fixed for the process; the history
    // budget is resolved per turn from the active model so `//model` switches
    // are honoured (see `turn_policy_for`).
    // A policy file is an overlay on the session host's policy. Without a
    // session host, this process executes: the configured
    // `session_fabric.approval_policy` is the base, and the file the overlay.
    let approval_overlay = match &args.approval_policy {
        Some(path) => {
            let (config, policy, warnings) = config::load_policy_file(path)?;
            for warning in warnings {
                eprintln!("xshell: approval policy: {warning}");
            }
            Some((config, policy))
        }
        None => None,
    };
    let base_policy = TurnPolicy::new(args.approval)
        .with_sensitive_paths(model_config.session_fabric.sensitive_paths())
        // The block classes plus xshell's own state, config and audit
        // directories, which standalone turns may not read either (F24).
        .with_blocked_paths(model_config.session_fabric.protected_paths(
            None,
            Some(&config_path),
            model_config.audit.directory.as_deref(),
        ))
        .with_rules(xshell_execution::ApprovalRules {
            base: {
                let (policy, warnings) = model_config.session_fabric.approval_policy()?;
                for warning in warnings {
                    eprintln!("xshell: approval policy: {warning}");
                }
                policy
            },
            overlay: approval_overlay.as_ref().map(|(_, policy)| policy.clone()),
        });
    let overlay_config = approval_overlay.map(|(config, _)| config);
    let viewers = ViewerRegistry::with_builtins();
    let mut active_model = model_config.resolve_startup(
        args.profile.as_deref(),
        ModelOverrides {
            provider: args.provider,
            model: args.model.clone(),
            base_url: args.base_url.clone(),
            api_key_env: args.api_key_env.clone(),
        },
    )?;
    // An explicit profile choice outlives `//model` switches; without one, the
    // active model profile's choice (or `agent.limits`) applies.
    let mut explicit_limits = args.limits.clone();
    // Images uploaded with //attach for the next agent message.
    let mut attachments: Vec<xshell_core::ImageRef> = Vec::new();
    // Images //view copied from another host for the local image viewer.
    let mut viewed_images = view::ViewedImages::default();
    if let Some(name) = &explicit_limits {
        model_config.limit_profile(name)?;
    }
    let mut cwd = xshell_execution::validate_working_directory(&args.cwd)
        .with_context(|| format!("cannot use working directory {}", args.cwd.display()))?;
    let mut history = vec![ChatMessage::system(args.system_prompt.clone())];
    // The model this client's own configuration and command line chose. A
    // session on a newly connected host starts with it (or with the local
    // profile of the active binding's name), never with a binding another
    // host supplied.
    let startup_model = active_model.clone();
    let (mut sessions, restored) = SessionRuntime::start(
        &model_config.session_fabric,
        args.session.as_deref(),
        &active_model,
        &cwd,
        &history,
    )?;
    if let Some(snapshot) = restored {
        restore_session_state(
            snapshot,
            &mut active_model,
            &mut cwd,
            &mut history,
            &args.system_prompt,
        )?;
    }
    let mut agent = build_adapter(&active_model, !sessions.enabled())?;
    let mut audit = AuditRuntime::start(&model_config.audit)?;
    if sessions.enabled() {
        audit.delegate_execution_events();
    }
    audit.append(AuditEvent::SessionStarted {
        client_version: env!("CARGO_PKG_VERSION").into(),
        cwd: cwd.display().to_string(),
        model_profile: active_model_label(&active_model).into(),
        provider: format!("{:?}", active_model.provider),
        model: active_model.model.clone(),
        endpoint: active_model.base_url.clone(),
        system_prompt: args.system_prompt.clone(),
        approval: args.approval.to_string(),
    })?;
    audit_logical_session_attached(&mut audit, &sessions, "startup")?;
    let model_profiles: Vec<String> = model_config.models.keys().cloned().collect();
    choices::set_profiles(&model_config);
    let mut editor = Editor::<XshellHelper, DefaultHistory>::new()
        .context("could not initialize terminal input")?;
    let controller_actions = bind_controller_keys(&mut editor, pty_escape);
    // Ctrl-D leaves xshell even with text on the line (unless it is the
    // escape prefix).
    if pty_escape != 0x04 {
        completion::bind_quit_key(&mut editor);
    }
    editor.set_helper(Some(XshellHelper::new(cwd.clone(), model_profiles)));
    refresh_session_completions(&mut sessions, &mut editor);
    refresh_shell_completions(&sessions, &mut editor);

    // The chat screen: header bar, model bar, and the transcript between
    // them, set in by a margin; //status reports what the old start-up
    // block printed.
    let _frame = chat::enter(
        &session_label(&sessions),
        &compact_path(&cwd),
        &active_model.model,
        active_model.context_tokens,
    );
    let render_options = if chat::active() {
        render_options.narrower(chat::MARGIN.len() + chat::RIGHT_PAD)
    } else {
        render_options
    };
    // The first few sessions say how to get help and how to leave.
    if take_help_hint() {
        println!(
            "{}//help for commands; //quit or Ctrl-D to exit\n",
            chat::MARGIN
        );
    }
    let mut first_prompt = true;

    resume_active_session(
        &mut sessions,
        pty_escape,
        &mut active_model,
        &mut agent,
        &mut cwd,
        &mut history,
        &args.system_prompt,
        &mut editor,
        &mut audit,
        render_options,
    )?;

    let mut sticky_shell = false;
    let exit_reason = loop {
        // A turn detached with the escape prefix keeps running on the daemon.
        // Once it finishes, take the conversation it produced.
        match sessions.take_finished_turn() {
            Ok(Some(snapshot)) => {
                println!("xshell: the session's agent turn finished; //resume shows its output");
                apply_runtime_snapshot(
                    snapshot,
                    &mut active_model,
                    &mut agent,
                    &mut cwd,
                    &mut history,
                    &args.system_prompt,
                    &mut editor,
                    true,
                )?;
                refresh_shell_completions(&sessions, &mut editor);
            }
            Ok(None) => {}
            Err(error) => eprintln!(
                "xshell: cannot refresh the session: {}",
                crate::util::shown(&error)
            ),
        }
        let activity = sessions
            .active()
            .map_or("", |session| match &session.activity {
                xshell_session::SessionActivity::Idle => "",
                xshell_session::SessionActivity::AgentTurn { .. } => " agent-active",
                xshell_session::SessionActivity::InteractiveProcess { .. } => " interactive",
            });
        // The session, model and directory are in the header and model
        // bar; the prompt names only a session that is busy.
        let prompt = if activity.is_empty() {
            chat::prompt().to_owned()
        } else {
            format!("[{}{activity}] › ", session_label(&sessions))
        };

        chat::set_place(&session_label(&sessions), &compact_path(&cwd));
        chat::watch_recaps(sessions.local_active());
        chat::set_model(&active_model.model, active_model.context_tokens);
        choices::set_current(&active_model);
        chat::before_prompt(first_prompt);
        first_prompt = false;
        // A draft left in this session's input line comes back; what was
        // changed or queued during the last turn goes now.
        let draft_key = drafts_key(&sessions);
        let queued = live::take_next(&draft_key, activity.is_empty());
        let draft = drafts::get(&draft_key);
        let sent_for_the_person = queued.is_some();
        let read = if let Some(queued) = queued {
            chat::show_input(&queued);
            Ok(queued)
        } else if let Some(draft) = &draft {
            editor.readline_with_initial(&prompt, (draft.as_str(), ""))
        } else if sticky_shell {
            editor.readline_with_initial(&prompt, ("$", ""))
        } else {
            editor.readline(&prompt)
        };
        glow::unmark();
        resize::entered();
        let line = match read {
            Ok(line) => {
                if !sent_for_the_person {
                    chat::echo_input(&line, &prompt);
                }
                // A message sent takes the draft with it. A //command
                // (switching sessions, say) leaves it for when the person
                // comes back.
                if draft.is_some() && !line.trim_start().starts_with("//") {
                    drafts::clear(&draft_key);
                }
                line
            }
            Err(ReadlineError::Interrupted) if completion::take_quit() => break "eof",
            Err(ReadlineError::Interrupted) => {
                if let Some(action) = controller_actions.take() {
                    // Leaving the prompt for another session keeps what
                    // was typed as this session's draft.
                    drafts::set(&draft_key, &controller_actions.take_line());
                    match action {
                        xshell_pty::ControllerAction::Help => {
                            print_controller_help()?;
                        }
                        xshell_pty::ControllerAction::Detach => {
                            println!("xshell: already at the session-control prompt");
                        }
                        xshell_pty::ControllerAction::Terminate => {
                            match sessions.stop_current_activity() {
                                Ok(outcome) => println!("xshell: {outcome}"),
                                Err(error) => eprintln!("xshell: {}", crate::util::shown(&error)),
                            }
                        }
                        action => match switch_from_controller_action(&mut sessions, action) {
                            Ok(Some(snapshot)) => {
                                apply_runtime_snapshot(
                                    snapshot,
                                    &mut active_model,
                                    &mut agent,
                                    &mut cwd,
                                    &mut history,
                                    &args.system_prompt,
                                    &mut editor,
                                    true,
                                )?;
                                refresh_shell_completions(&sessions, &mut editor);
                                refresh_session_completions(&mut sessions, &mut editor);
                                audit_logical_session_attached(
                                    &mut audit,
                                    &sessions,
                                    "escape_switch",
                                )?;
                                resume_active_session(
                                    &mut sessions,
                                    pty_escape,
                                    &mut active_model,
                                    &mut agent,
                                    &mut cwd,
                                    &mut history,
                                    &args.system_prompt,
                                    &mut editor,
                                    &mut audit,
                                    render_options,
                                )?;
                            }
                            Ok(None) => {}
                            Err(error) => eprintln!("xshell: {}", crate::util::shown(&error)),
                        },
                    }
                    continue;
                }
                println!("^C");
                // Ctrl-C at the prompt drops the line, and its draft.
                drafts::clear(&draft_key);
                continue;
            }
            Err(ReadlineError::Eof) => break "eof",
            Err(error) => return Err(error).context("terminal input failed"),
        };

        if !line.trim().is_empty() {
            let _ = editor.add_history_entry(line.as_str());
        }

        // A mistyped //command: offer the nearest one; ⏎ runs it instead.
        let line = match classify_input(&line) {
            InputRoute::Control(ControlCommand::Unknown { name, .. }) => {
                match typo::suggest(&name) {
                    Some(command)
                        if typo::confirm(&format!("//{name}"), &format!("//{command}")) =>
                    {
                        typo::corrected(&line, &name, command)
                    }
                    Some(_) => continue,
                    None => line,
                }
            }
            _ => line,
        };
        let route = apply_sticky_shell_mode(classify_input(&line), &mut sticky_shell);
        // //sessions, //session and //resume open the session picker;
        // //resume NAME switches straight to it.
        let route = match route {
            InputRoute::Control(ControlCommand::Resume(names)) if !names.is_empty() => {
                InputRoute::Control(ControlCommand::Switch(names))
            }
            InputRoute::Control(ControlCommand::Sessions | ControlCommand::Resume(_))
                if !sessions.enabled() && chat::active() =>
            {
                match sessions_ui::pick_local_session() {
                    Some(route) => route,
                    None => continue,
                }
            }
            InputRoute::Control(ControlCommand::Sessions | ControlCommand::Resume(_))
                if sessions.enabled() && chat::active() =>
            {
                match sessions_ui::pick_session(&mut sessions) {
                    Ok(Some(route)) => route,
                    Ok(None) => continue,
                    Err(error) => {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                        continue;
                    }
                }
            }
            route => route,
        };
        // //model and //think open the list to choose from; adding a model
        // opens its form, and the chat goes on with what it saved.
        let route = match choices::opened_by(&route) {
            Some(kind) if chat::active() => match choices::pick(kind) {
                Some(route) => route,
                None => continue,
            },
            _ => route,
        };
        let route = match route {
            InputRoute::Control(ControlCommand::Model(model_args))
                if model_args == ["add"] && chat::active() =>
            {
                match model::add_model(&config_path, &mut model_config, sessions.enabled()) {
                    Ok(Some(route)) => {
                        if let Some(helper) = editor.helper_mut() {
                            helper
                                .set_model_profiles(model_config.models.keys().cloned().collect());
                        }
                        route
                    }
                    Ok(None) => continue,
                    Err(error) => {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                        continue;
                    }
                }
            }
            route => route,
        };
        if !matches!(route, InputRoute::Empty) {
            // Control commands never reach the daemon; always record them.
            // Agent and shell input is recorded by whichever process runs it.
            if matches!(route, InputRoute::Control(_)) {
                audit.append(AuditEvent::Input {
                    route: input_route_name(&route).into(),
                    text: line.clone(),
                    images: Vec::new(),
                })?;
            } else {
                audit.append_execution(AuditEvent::Input {
                    route: input_route_name(&route).into(),
                    text: line.clone(),
                    images: Vec::new(),
                })?;
            }
        }

        if matches!(route, InputRoute::Agent(_) | InputRoute::Shell(_))
            && sessions
                .active()
                .is_some_and(|session| session.activity.is_interactive_process())
        {
            eprintln!(
                "xshell: this session has an interactive process; use //resume, //switch, or //stop"
            );
            continue;
        }

        match route {
            InputRoute::Empty => {}
            InputRoute::Shell(command) => {
                if sessions.enabled() {
                    if xshell_pty::controller_is_terminal() && !is_simple_cd(&command) {
                        let previous_session = sessions.active().map(|session| session.id.clone());
                        let result = match run_session_pty(&mut sessions, &command, pty_escape) {
                            Ok(outcome) => outcome,
                            Err(error) => {
                                eprintln!("xshell: {}", crate::util::shown(&error));
                                TerminalFocusOutcome {
                                    description: format!("error: {error:#}"),
                                }
                            }
                        };
                        if result.description != "exit status: 0"
                            && !result.description.starts_with("error:")
                        {
                            eprintln!("xshell: {}", result.description);
                        }
                        if sessions.active().map(|session| &session.id) != previous_session.as_ref()
                        {
                            let snapshot = sessions.refresh_snapshot()?;
                            apply_runtime_snapshot(
                                snapshot,
                                &mut active_model,
                                &mut agent,
                                &mut cwd,
                                &mut history,
                                &args.system_prompt,
                                &mut editor,
                                true,
                            )?;
                            refresh_shell_completions(&sessions, &mut editor);
                            refresh_session_completions(&mut sessions, &mut editor);
                            audit_logical_session_attached(&mut audit, &sessions, "escape_switch")?;
                            resume_active_session(
                                &mut sessions,
                                pty_escape,
                                &mut active_model,
                                &mut agent,
                                &mut cwd,
                                &mut history,
                                &args.system_prompt,
                                &mut editor,
                                &mut audit,
                                render_options,
                            )?;
                        } else {
                            // The process may have exited, returning this session
                            // to its ordinary prompt.
                            sessions.refresh_snapshot()?;
                        }
                        continue;
                    }
                    // `$` commands are bounded by their own timeout, not
                    // the agent turn limits.
                    let result = sessions.submit(
                        TurnInput::Shell {
                            command: command.clone(),
                        },
                        args.approval,
                        xshell_execution::TurnLimits::default(),
                        overlay_config.clone(),
                    );
                    if let Err(error) = result.and_then(|_| {
                        resume_active_session(
                            &mut sessions,
                            pty_escape,
                            &mut active_model,
                            &mut agent,
                            &mut cwd,
                            &mut history,
                            &args.system_prompt,
                            &mut editor,
                            &mut audit,
                            render_options,
                        )
                    }) {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                    }
                    continue;
                }
                let previous_cwd = cwd.clone();
                let outcome = match run_shell(&command, &mut cwd) {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                        format!("error: {error:#}")
                    }
                };
                if cwd != previous_cwd {
                    audit.append(AuditEvent::WorkingDirectoryChanged {
                        cwd: cwd.display().to_string(),
                    })?;
                }
                audit.append(AuditEvent::ShellFinished {
                    command,
                    outcome,
                    cwd: cwd.display().to_string(),
                })?;
                if let Some(helper) = editor.helper_mut() {
                    helper.set_cwd(cwd.clone());
                }
            }
            InputRoute::Control(ControlCommand::Quit) => {
                sessions.sync(&active_model, &cwd, &history)?;
                let detached = sessions.active().cloned();
                if sessions.detach().is_ok() {
                    audit_logical_session_detached(&mut audit, detached.as_ref(), "quit")?;
                }
                break "quit";
            }
            // //audit on sets auditing up. Turning it off is a change to the
            // configuration only, so an agent typing //audit off cannot
            // stop the record.
            InputRoute::Control(ControlCommand::Audit(audit_args)) if audit_args == ["off"] => {
                if model_config.audit.enabled {
                    eprintln!(
                        "xshell: auditing stays on until the configuration says otherwise: \
                         [audit] enabled = false in {}, then start xshell again",
                        crate::util::compact_path(&config_path)
                    );
                } else {
                    println!("auditing is off");
                }
            }
            InputRoute::Control(ControlCommand::Audit(audit_args)) if audit_args == ["on"] => {
                if model_config.audit.enabled {
                    println!("auditing is already on · //audit browses the trail");
                    continue;
                }
                crate::chat::notice("starting the audit service…");
                let paths = match audit_setup::turn_on(&config_path) {
                    Ok(paths) => paths,
                    Err(error) => {
                        eprintln!("xshell: auditing is not on: {}", crate::util::shown(&error));
                        continue;
                    }
                };
                match XshellConfig::load(Some(&config_path)) {
                    Ok((fresh, _)) => model_config.audit = fresh.audit,
                    Err(error) => {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                        continue;
                    }
                }
                // This process records from now on.
                match AuditRuntime::start(&model_config.audit) {
                    Ok(started) => {
                        audit = started;
                        if sessions.enabled() {
                            audit.delegate_execution_events();
                        }
                        audit.append(AuditEvent::SessionStarted {
                            client_version: env!("CARGO_PKG_VERSION").into(),
                            cwd: cwd.display().to_string(),
                            model_profile: active_model_label(&active_model).into(),
                            provider: format!("{:?}", active_model.provider),
                            model: active_model.model.clone(),
                            endpoint: active_model.base_url.clone(),
                            system_prompt: args.system_prompt.clone(),
                            approval: args.approval.to_string(),
                        })?;
                        audit_logical_session_attached(&mut audit, &sessions, "audit on")?;
                    }
                    Err(error) => {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                        continue;
                    }
                }
                println!(
                    "auditing is on · signed logs in {} · //audit browses them",
                    paths.directory.display()
                );
                println!(
                    "the service runs as you: it shows accidents and changes from other \
                     accounts, not ones made as you (docs/auditing.md has the protected setup)"
                );
                if sessions.enabled() {
                    // xshelld reads the configuration when it starts.
                    let restart = crate::chat::ask(
                        "restart xshelld and xshell so sessions are recorded too?",
                        "⏎ restart now (ends the chats it holds) · esc later",
                    );
                    if restart.is_some_and(|answer| answer.is_empty()) {
                        restart_with_audit();
                    } else {
                        println!("xshelld records once it restarts: xshelld service restart");
                    }
                }
            }
            // //audit status reports; //audit [SESSION] opens the browser.
            InputRoute::Control(ControlCommand::Audit(audit_args))
                if audit_args.first().is_none_or(|first| first != "status") =>
            {
                if let Err(error) =
                    audit::browse(&model_config.audit, audit_args.first().map(String::as_str))
                {
                    crate::chat::notice(&crate::util::shown(&error));
                }
            }
            InputRoute::Control(ControlCommand::History) => {
                for (index, entry) in editor.history().iter().enumerate() {
                    println!("{:>5}  {entry}", index + 1);
                }
            }
            InputRoute::Control(ControlCommand::Connect(connect_args)) => {
                let options = match parse_connect_options(&connect_args) {
                    Ok(options) => options,
                    Err(error) => {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                        continue;
                    }
                };
                if let Err(error) = sessions.sync(&active_model, &cwd, &history) {
                    eprintln!(
                        "xshell: cannot synchronize current session: {}",
                        crate::util::shown(&error)
                    );
                    continue;
                }
                let connect_model =
                    match model_config.model_for_host(&active_model, None, &startup_model) {
                        Ok(model) => model,
                        Err(error) => {
                            eprintln!("xshell: {}", crate::util::shown(&error));
                            continue;
                        }
                    };
                match sessions.connect_ssh(
                    &options.destination,
                    options.session.as_deref(),
                    &model_config.session_fabric.default_session,
                    &connect_model,
                    &args.system_prompt,
                ) {
                    Ok(snapshot) => {
                        apply_runtime_snapshot(
                            snapshot,
                            &mut active_model,
                            &mut agent,
                            &mut cwd,
                            &mut history,
                            &args.system_prompt,
                            &mut editor,
                            true,
                        )?;
                        refresh_shell_completions(&sessions, &mut editor);
                        audit_logical_session_attached(&mut audit, &sessions, "connect_ssh")?;
                        refresh_session_completions(&mut sessions, &mut editor);
                        println!("connected to {}", session_label(&sessions));
                    }
                    Err(error) => eprintln!("xshell: {}", crate::util::shown(&error)),
                }
            }
            InputRoute::Control(ControlCommand::Sessions) => {
                if let Err(error) = print_sessions(&mut sessions) {
                    eprintln!("xshell: {}", crate::util::shown(&error));
                }
                refresh_session_completions(&mut sessions, &mut editor);
            }
            InputRoute::Control(ControlCommand::Stop(stop_args)) => {
                if !stop_args.is_empty() {
                    eprintln!("xshell: usage: //stop");
                    continue;
                }
                match sessions.stop_current_activity() {
                    Ok(outcome) => println!("xshell: {outcome}"),
                    Err(error) => eprintln!("xshell: {}", crate::util::shown(&error)),
                }
            }
            InputRoute::Control(ControlCommand::Resume(resume_args)) => {
                if !resume_args.is_empty() {
                    eprintln!("xshell: usage: //resume");
                    continue;
                }
                if let Err(error) = resume_active_session(
                    &mut sessions,
                    pty_escape,
                    &mut active_model,
                    &mut agent,
                    &mut cwd,
                    &mut history,
                    &args.system_prompt,
                    &mut editor,
                    &mut audit,
                    render_options,
                ) {
                    eprintln!(
                        "xshell: could not resume session activity: {}",
                        crate::util::shown(&error)
                    );
                }
            }
            InputRoute::Control(ControlCommand::Switch(session_args)) => {
                let selector = match session_args.as_slice() {
                    [selector] => selector,
                    _ => {
                        eprintln!("xshell: usage: //switch SESSION");
                        continue;
                    }
                };
                match switch_session(
                    selector,
                    &mut sessions,
                    &mut active_model,
                    &mut agent,
                    &mut cwd,
                    &mut history,
                    &args.system_prompt,
                    &mut editor,
                ) {
                    Ok(()) => {
                        refresh_shell_completions(&sessions, &mut editor);
                        audit_logical_session_attached(&mut audit, &sessions, "switch")?;
                        refresh_session_completions(&mut sessions, &mut editor);
                        if let Err(error) = resume_active_session(
                            &mut sessions,
                            pty_escape,
                            &mut active_model,
                            &mut agent,
                            &mut cwd,
                            &mut history,
                            &args.system_prompt,
                            &mut editor,
                            &mut audit,
                            render_options,
                        ) {
                            eprintln!(
                                "xshell: could not resume session activity: {}",
                                crate::util::shown(&error)
                            );
                        }
                    }
                    Err(error) => eprintln!("xshell: {}", crate::util::shown(&error)),
                }
            }
            InputRoute::Control(ControlCommand::Name(name_args)) => {
                if let Err(error) = sessions_ui::name_session(&mut sessions, &name_args) {
                    crate::chat::notice(&crate::util::shown(&error));
                }
                refresh_session_completions(&mut sessions, &mut editor);
            }
            InputRoute::Control(ControlCommand::New(session_args)) => {
                match create_session(
                    session_args,
                    &model_config,
                    &mut sessions,
                    &mut active_model,
                    &mut agent,
                    &mut cwd,
                    &mut history,
                    &args.system_prompt,
                    &mut editor,
                    &startup_model,
                ) {
                    Ok(()) => {
                        refresh_shell_completions(&sessions, &mut editor);
                        audit_logical_session_attached(&mut audit, &sessions, "create")?;
                        refresh_session_completions(&mut sessions, &mut editor);
                    }
                    Err(error) => eprintln!("xshell: {}", crate::util::shown(&error)),
                }
            }
            InputRoute::Control(ControlCommand::Detach) => {
                sessions.sync(&active_model, &cwd, &history)?;
                let detached = sessions.active().cloned();
                if let Err(error) = sessions.detach() {
                    eprintln!("xshell: {}", crate::util::shown(&error));
                    continue;
                }
                audit_logical_session_detached(&mut audit, detached.as_ref(), "detach")?;
                break "detach";
            }
            InputRoute::Control(ControlCommand::Close(close_args)) => {
                if !close_args.is_empty() {
                    eprintln!("xshell: usage: //close");
                    continue;
                }
                sessions.sync(&active_model, &cwd, &history)?;
                let closed = sessions.active().cloned();
                let fallback = match sessions.close_current_and_fallback() {
                    Ok(result) => result,
                    Err(error) => {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                        continue;
                    }
                };
                if let Err(error) = backlog::redraw_if_pending(&mut sessions, render_options) {
                    eprintln!(
                        "xshell: could not redraw session output: {}",
                        crate::util::shown(&error)
                    );
                }
                audit_logical_session_detached(&mut audit, closed.as_ref(), "close")?;
                println!(
                    "closed session {}",
                    closed
                        .as_ref()
                        .map(|session| session.name.as_str())
                        .unwrap_or("(unknown)")
                );
                let Some(snapshot) = fallback else {
                    break "close";
                };
                restore_session_state(
                    snapshot,
                    &mut active_model,
                    &mut cwd,
                    &mut history,
                    &args.system_prompt,
                )?;
                agent = build_adapter(&active_model, false)?;
                if let Some(helper) = editor.helper_mut() {
                    helper.set_cwd(cwd.clone());
                }
                refresh_shell_completions(&sessions, &mut editor);
                audit_logical_session_attached(&mut audit, &sessions, "close_fallback")?;
                refresh_session_completions(&mut sessions, &mut editor);
                println!("switched to {}", session_label(&sessions));
            }
            InputRoute::Control(ControlCommand::Model(model_args)) => {
                if let Err(error) = handle_model_command(
                    model_args,
                    &model_config,
                    &mut active_model,
                    &mut agent,
                    &mut history,
                    &args.system_prompt,
                    &mut audit,
                    sessions.enabled(),
                ) {
                    eprintln!("xshell: {}", crate::util::shown(&error));
                }
            }
            InputRoute::Control(ControlCommand::Think(think_args)) => {
                if let Err(error) = crate::model::handle_think_command(
                    think_args,
                    &model_config,
                    &mut active_model,
                    &mut agent,
                    sessions.enabled(),
                ) {
                    eprintln!("xshell: {}", crate::util::shown(&error));
                }
            }
            InputRoute::Control(ControlCommand::Limits(limits_args)) => {
                match limits_args.as_slice() {
                    [] => {}
                    [name] => match model_config.limit_profile(name) {
                        Ok(_) => explicit_limits = Some(name.clone()),
                        Err(error) => {
                            eprintln!("xshell: {}", crate::util::shown(&error));
                            continue;
                        }
                    },
                    _ => {
                        eprintln!("xshell: usage: //limits [PROFILE]");
                        continue;
                    }
                }
                match current_limits(&model_config, explicit_limits.as_deref(), &active_model) {
                    Ok((name, limits)) => {
                        println!("limits: {name} — {}", limits.summary());
                        println!(
                            "profiles: {}",
                            model_config.limit_profile_names().join(", ")
                        );
                        if sessions.enabled() {
                            println!(
                                "the session host may lower these to its own ceiling \
(session_fabric.max_limits)"
                            );
                        }
                    }
                    Err(error) => eprintln!("xshell: {}", crate::util::shown(&error)),
                }
            }
            InputRoute::Control(ControlCommand::Attach(path)) => {
                let base = editor
                    .helper()
                    .map_or_else(|| cwd.clone(), XshellHelper::attachment_base);
                match attach::handle_attach(
                    &path,
                    &base,
                    &mut sessions,
                    &active_model,
                    &mut attachments,
                ) {
                    Ok(message) => println!("{message}"),
                    Err(error) => eprintln!("xshell: {}", crate::util::shown(&error)),
                }
            }
            InputRoute::Control(ControlCommand::View(view_args)) => {
                if let Err(error) = handle_view(
                    &view_args,
                    &mut sessions,
                    &cwd,
                    &viewers,
                    render_options,
                    &model_config.view,
                    &mut audit,
                    &mut viewed_images,
                ) {
                    eprintln!("xshell: {}", crate::util::shown(&error));
                }
            }
            InputRoute::Control(command) => handle_control(
                command,
                agent.as_ref(),
                &active_model,
                &audit,
                &sessions,
                &cwd,
                args.approval,
            ),
            InputRoute::Agent(message) => {
                let limits = match current_limits(
                    &model_config,
                    explicit_limits.as_deref(),
                    &active_model,
                ) {
                    Ok((_, limits)) => limits,
                    Err(error) => {
                        eprintln!("xshell: {}", crate::util::shown(&error));
                        continue;
                    }
                };
                chat::turn_started(message.len());
                live::set_model_steers(agent.supports_steering());
                live::set_history(editor.history().iter().cloned().collect());
                if sessions.enabled() {
                    // Pending attachments go with this message, whether or
                    // not the session host accepts it.
                    let result = sessions.submit(
                        TurnInput::Agent {
                            message: message.clone(),
                            images: std::mem::take(&mut attachments),
                        },
                        args.approval,
                        limits,
                        overlay_config.clone(),
                    );
                    if let Err(error) = result.and_then(|_| {
                        resume_active_session(
                            &mut sessions,
                            pty_escape,
                            &mut active_model,
                            &mut agent,
                            &mut cwd,
                            &mut history,
                            &args.system_prompt,
                            &mut editor,
                            &mut audit,
                            render_options,
                        )
                    }) {
                        let _ = audit.append_execution(AuditEvent::AgentError {
                            message: format!("{error:#}"),
                        });
                        chat::agent_error(&crate::util::shown(&error));
                        chat::turn_finished(true);
                    } else {
                        chat::turn_finished(false);
                    }
                    continue;
                }
                let turn_policy = turn_policy_for(
                    &base_policy,
                    &model_config.session_fabric.compaction,
                    &active_model,
                    limits,
                );
                if let Err(error) = run_agent_turn(
                    agent.as_mut(),
                    &mut history,
                    message,
                    &cwd,
                    &turn_policy,
                    &mut audit,
                    render_options,
                    pty_escape,
                )
                .await
                {
                    let _ = audit.append(AuditEvent::AgentError {
                        message: format!("{error:#}"),
                    });
                    chat::agent_error(&crate::util::shown(&error));
                    chat::turn_finished(true);
                } else {
                    chat::turn_finished(false);
                }
            }
            InputRoute::StickyShell(_) => {
                unreachable!("sticky shell routes are normalized before dispatch")
            }
        }
        // What was sent during a turn joins the input history.
        for sent in live::take_sent() {
            let _ = editor.add_history_entry(sent.as_str());
        }
        if let Err(error) = sessions.sync(&active_model, &cwd, &history) {
            eprintln!("xshell: {}", crate::util::shown(&error));
        }
    };

    sessions.sync(&active_model, &cwd, &history)?;
    audit.close(exit_reason)
}

/// Whose draft the input line holds: the active session's, or this
/// process's own without a session host.
pub(crate) fn drafts_key(sessions: &session::SessionRuntime) -> String {
    sessions
        .active()
        .map_or_else(|| drafts::LOCAL.to_owned(), |session| session.id.clone())
}

/// The limit profile that applies to the next turn, and its limits.
fn current_limits(
    config: &XshellConfig,
    explicit: Option<&str>,
    active: &config::ActiveModel,
) -> Result<(String, xshell_execution::TurnLimits)> {
    let name = config.limits_name_for(explicit, active);
    let limits = config.limit_profile(&name)?;
    Ok((name, limits))
}

/// Warn when the configured PTY escape prefix takes over a terminal function.
///
/// Such a prefix stays valid: the user may be driving an environment that does
/// not privilege that key. But it is consumed before the line editor and before
/// any attached full-screen program, so it is worth saying out loud instead of
/// leaving the user to discover that Enter or Tab stopped working.
fn pty_escape_warning(configured: &str, escape_prefix: u8) -> Option<String> {
    let shadowed = xshell_pty::shadowed_terminal_key(escape_prefix)?;
    Some(format!(
        "xshell: warning: pty_escape = \"{configured}\" takes over {shadowed}; \
         that key no longer reaches the prompt or an attached program. \
         Press it twice to send it literally, or choose another prefix."
    ))
}

/// Restart xshelld so it reads the configuration again, then start this
/// xshell over in its place, with the same arguments.
fn restart_with_audit() {
    use std::os::unix::process::CommandExt;
    let xshelld = splash::daemon::find();
    let Some(xshelld) = xshelld else {
        eprintln!("xshell: xshelld is not installed beside xshell; restart it by hand");
        return;
    };
    let status = std::process::Command::new(&xshelld)
        .args(["service", "restart"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !status.is_ok_and(|status| status.success()) {
        eprintln!("xshell: xshelld did not restart: run xshelld service restart");
        return;
    }
    chat::leave_now();
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let error = std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .exec();
    std::eprintln!("xshell: could not start again: {error}; start xshell yourself");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    #[test]
    fn pty_escape_warns_only_when_it_takes_over_a_terminal_function() {
        let warning_for = |configured: &str| {
            let prefix = xshell_pty::parse_escape_prefix(configured).unwrap();
            pty_escape_warning(configured, prefix)
        };

        // The shipped default and ordinary alternatives stay quiet.
        assert_eq!(warning_for("ctrl-]"), None);
        assert_eq!(warning_for("ctrl-a"), None);
        assert_eq!(warning_for("x"), None);

        let enter = warning_for("ctrl-m").expect("ctrl-m takes over Enter");
        assert!(enter.contains("pty_escape = \"ctrl-m\""));
        assert!(enter.contains("Enter (submit)"));
        assert!(
            enter.contains("twice"),
            "the warning must point at the literal-send escape hatch: {enter}"
        );

        for configured in ["ctrl-c", "ctrl-d", "ctrl-h", "ctrl-i", "ctrl-["] {
            assert!(
                warning_for(configured).is_some(),
                "{configured} takes over a terminal function and must warn"
            );
        }
    }

    #[test]
    fn approval_modes_parse() {
        assert_eq!(
            ApprovalPolicy::from_str("ask", false).unwrap(),
            ApprovalPolicy::Ask
        );
        assert_eq!(
            ApprovalPolicy::from_str("auto", false).unwrap(),
            ApprovalPolicy::Auto
        );
        assert_eq!(
            ApprovalPolicy::from_str("off", false).unwrap(),
            ApprovalPolicy::Off
        );
        assert_eq!(
            ApprovalPolicy::from_str("auto-sensitive", false).unwrap(),
            ApprovalPolicy::AutoSensitive
        );
        assert!(ApprovalPolicy::from_str("yolo", false).is_err());
    }
}
