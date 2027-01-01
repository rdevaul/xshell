//! The welcome screen shown when xshell starts at a terminal: the mark, the
//! model it will use and whether that model answers, and a one-screen way
//! to add one. See docs/welcome-screen.md.

mod app;
pub(crate) mod daemon;
mod endpoint;
mod galaxy;
mod logo;
mod probe;
pub(crate) mod save;
mod screen;
mod term;

use crate::config::{ModelProfile, XshellConfig};
use anyhow::Result;
use app::{Action, App, Chat, Field, Profile, Setup, Status, Step, View};
pub(crate) use logo::hash;
pub(crate) use probe::default_think;
pub(crate) use screen::Depth;

/// The colour depth the environment points to: 24-bit unless it names one
/// of the few terminals that show less, or says otherwise.
pub(crate) fn colour_depth() -> Option<Depth> {
    term::depth_from_env(|name| std::env::var(name).ok())
}
use logo::{Mark, Px, rgb};
use screen::{Frame, Screen, Style};
pub(crate) use screen::{Rgb, to_256};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use term::RawTerminal;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Go on into the shell, in this session when one is named.
    Start(Option<String>),
    /// Leave xshell.
    Quit,
}

/// Whether to show the welcome screen: both ends are a terminal and
/// `XSHELL_NO_WELCOME` is not set, unless `forced` (`xshell setup`).
pub fn wanted(forced: bool) -> bool {
    // SAFETY: isatty only inspects the descriptors.
    let terminal =
        unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1 };
    if !terminal {
        return false;
    }
    forced
        || std::env::var_os("XSHELL_NO_WELCOME")
            .is_none_or(|value| value.is_empty() || value == "0")
}

const BACKGROUND: Rgb = Rgb(11, 11, 14);
const GREY: Rgb = Rgb(144, 140, 135);
const DIM: Rgb = Rgb(124, 120, 115);
/// One red for the screen's text, as on the chat's bottom row (#e10f32;
/// xterm 160 in 256 colours).
const CRIMSON: Rgb = Rgb(236, 42, 30);

/// The colour of character `index` of `count` in a word set in xshell's
/// red: a subtle gradient from a slightly orange red to a slightly crimson
/// one, averaging the red above.
pub(crate) fn red_gradient(index: usize, count: usize) -> Rgb {
    const FROM: [f32; 3] = [252.0, 84.0, 20.0];
    const TO: [f32; 3] = [232.0, 30.0, 40.0];
    let t = if count > 1 {
        index as f32 / (count - 1) as f32
    } else {
        0.5
    };
    Rgb::from_f32(logo::lerp(FROM, TO, t))
}

/// `text` as spans in the red gradient, bold.
fn red_spans(text: &str) -> Vec<(String, Style)> {
    let count = text.chars().count();
    text.chars()
        .enumerate()
        .map(|(index, ch)| span(ch.to_string(), Style::fg(red_gradient(index, count)).bold()))
        .collect()
}
const AMBER: Rgb = Rgb(230, 180, 80);
const RED: Rgb = Rgb(255, 30, 55);
const DOT_GREY: Rgb = Rgb(85, 85, 92);
/// The chat's gold (xterm 214): what is waiting on the person.
const GOLD: Rgb = Rgb(255, 175, 0);

enum Event {
    Checked(String, Status),
    Discovered(Result<probe::Discovery, (String, bool)>),
    Scanned(Vec<probe::Discovery>),
    Finished(Result<(Profile, String, Status), (String, bool)>),
    /// The daemon answers (with whether systemd stops it at logout), or
    /// did not start.
    Daemon(Result<bool, String>),
    /// The setup's answers could not be saved.
    NotSaved(String),
    Lingered(Result<(), String>),
}

fn failure(error: &anyhow::Error) -> (String, bool) {
    (probe::reason(error), probe::key_needed(error))
}

/// The key a profile uses: its variable, or the file its key command reads.
fn profile_key(profile: &ModelProfile) -> Option<String> {
    if let Some(variable) = &profile.api_key_env {
        return std::env::var(variable).ok();
    }
    match profile.api_key_command.as_deref() {
        Some([program, path]) if program == "cat" || program.ends_with("/cat") => {
            std::fs::read_to_string(path)
                .ok()
                .map(|key| key.trim().to_owned())
        }
        _ => None,
    }
}

fn chosen_profile(config: &XshellConfig, name: Option<&str>) -> Option<Profile> {
    let name = name
        .map(str::to_owned)
        .or_else(|| config.default_model.clone())
        .or_else(|| {
            (config.models.len() == 1)
                .then(|| config.models.keys().next().cloned())
                .flatten()
        })?;
    let profile = config.models.get(&name)?;
    Some(profile_from(name, profile))
}

/// Every model profile saved in the configuration.
fn all_profiles(config: &XshellConfig) -> Vec<Profile> {
    config
        .models
        .iter()
        .map(|(name, profile)| profile_from(name.clone(), profile))
        .collect()
}

fn profile_from(name: String, profile: &ModelProfile) -> Profile {
    let base_url = profile
        .base_url
        .clone()
        .unwrap_or_else(|| match profile.provider.as_str() {
            "ollama" => "http://127.0.0.1:11434".into(),
            "anthropic" => "https://api.anthropic.com".into(),
            _ => "https://api.openai.com/v1".into(),
        });
    Profile {
        name,
        provider: profile.provider.as_str().into(),
        model: profile.model.clone(),
        base_url,
        context_tokens: profile.context_tokens,
        key: profile_key(profile),
    }
}

/// Ports model servers listen on: Ollama, LM Studio, llama.cpp, vLLM,
/// SGLang, then ports custom OpenAI-compatible runners often use.
const SCAN_PORTS: &[u16] = &[
    11434, 1234, 8080, 8000, 30000, 8001, 8002, 8081, 8888, 5000, 5001, 7860, 9000, 4000,
];

/// The model servers on this machine, in `SCAN_PORTS` order.
async fn scan_here() -> Vec<probe::Discovery> {
    let client = probe::client();
    let mut tasks = tokio::task::JoinSet::new();
    for (order, port) in SCAN_PORTS.iter().enumerate() {
        let client = client.clone();
        let root = format!("http://127.0.0.1:{port}");
        tasks.spawn(async move {
            let found = tokio::time::timeout(
                Duration::from_secs(5),
                probe::discover(&client, &[root], None),
            )
            .await;
            (order, found)
        });
    }
    let mut servers = Vec::new();
    while let Some(Ok((order, found))) = tasks.join_next().await {
        if let Ok(Ok(found)) = found {
            servers.push((order, found));
        }
    }
    servers.sort_by_key(|(order, _)| *order);
    servers.into_iter().map(|(_, found)| found).collect()
}

async fn check(profile: Profile) -> Status {
    let client = probe::client();
    let roots = [profile.base_url.trim_end_matches('/').to_owned()];
    let found = match probe::discover(&client, &roots, profile.key.as_deref()).await {
        Ok(found) => found,
        Err(error) => return Status::Offline(probe::reason(&error)),
    };
    let missing = !found.models.is_empty()
        && !found
            .models
            .iter()
            .any(|model| *model == profile.model || *model == format!("{}:latest", profile.model));
    let info = if missing {
        probe::ModelInfo::default()
    } else {
        probe::inspect(&client, &found, &profile.model, profile.key.as_deref())
            .await
            .unwrap_or_default()
    };
    Status::Online {
        latency: found.latency,
        kind: found.kind,
        info,
        missing,
    }
}

async fn finish(
    config_path: std::path::PathBuf,
    default: bool,
    found: probe::Discovery,
    model: String,
    key: Option<String>,
) -> Result<(Profile, String, Status)> {
    let client = probe::client();
    let info = probe::inspect(&client, &found, &model, key.as_deref()).await?;
    let settings = save::settings(found.kind, &info);
    probe::test(
        &client,
        &found,
        &model,
        key.as_deref(),
        settings.context_tokens,
    )
    .await?;
    let saved = save::save(
        &config_path,
        &found,
        &model,
        key.as_deref(),
        &settings,
        default,
    )?;
    let shown = match std::env::var_os("HOME") {
        Some(home) => match saved.path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => saved.path.display().to_string(),
        },
        None => saved.path.display().to_string(),
    };
    let profile = Profile {
        name: saved.name.clone(),
        provider: found.kind.provider().into(),
        model: model.clone(),
        base_url: found.base_url(),
        context_tokens: settings.context_tokens,
        key,
    };
    let status = Status::Online {
        latency: found.latency,
        kind: found.kind,
        info,
        missing: false,
    };
    Ok((
        profile,
        format!(
            "✓ Model successfully loaded · saved as {} in {shown}",
            saved.name
        ),
        status,
    ))
}

/// Show the welcome screen until the person starts the shell or quits.
/// The setup (auto mode, high security, sessions) follows a model that
/// answers when `xshell setup` asked for it, when the configuration has
/// never recorded its answers, or once a model is added.
pub fn run(config: Option<&Path>, profile: Option<&str>, forced: bool) -> Result<Outcome> {
    let (loaded, config_path) = match XshellConfig::load(config) {
        Ok(loaded) => loaded,
        // A file named with --config or XSHELL_CONFIG that does not exist
        // yet: the welcome screen can create it.
        Err(_) if config.is_some_and(|path| !path.exists()) => (
            XshellConfig::default(),
            config.unwrap_or_else(|| Path::new("")).to_owned(),
        ),
        // The shell reports a configuration it cannot load.
        Err(_) => return Ok(Outcome::Start(None)),
    };
    let profile = chosen_profile(&loaded, profile);
    let profiles = all_profiles(&loaded);
    let chats = saved_chats(&loaded);
    let setup = forced || loaded.agent.approval.is_none();
    let (mut app, first) = App::new(profile, chats);
    app.profiles = profiles;
    if setup {
        app.setup = Some(Setup::default());
    }
    let handle = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| show(&handle, &config_path, &mut app, first))
}

/// Show the form that adds a model, without the rest of the welcome screen
/// or its setup, and return the name it was saved under. The default model
/// stays as it is, unless there was none.
pub fn add_model(config_path: &Path) -> Result<Option<String>> {
    let (mut app, first) = App::add_model();
    let handle = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| show(&handle, config_path, &mut app, first))?;
    Ok(app.added)
}

/// Save the setup's answers, then with `sessions` install `xshelld` and
/// wait for it to answer.
fn configure(config_path: &Path, auto: bool, high: bool, sessions: bool) -> Result<bool, String> {
    save::save_setup(config_path, auto, high, sessions).map_err(|error| {
        format!(
            "Could not save the setup: {}",
            probe::one_line(&format!("{error:#}"), 70)
        )
    })?;
    if !sessions {
        return Ok(false);
    }
    let Some(xshelld) = daemon::find() else {
        return Err(
            "xshelld is not installed. Run ./scripts/install.sh in the xshell checkout".into(),
        );
    };
    daemon::install(&xshelld, config_path).map_err(|reason| probe::one_line(&reason, 90))?;
    for _ in 0..20 {
        if daemon::answers(config_path) {
            return Ok(daemon::needs_linger());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("xshelld started but does not answer".into())
}

/// With the settings open: watch for the daemon, starting it again every
/// few seconds, until it answers or `stop` is set.
fn wait_for_daemon(
    config_path: &Path,
    stop: &std::sync::atomic::AtomicBool,
    events: &mpsc::Sender<Event>,
) {
    let xshelld = daemon::find();
    for tick in 0u32.. {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if daemon::answers(config_path) {
            let _ = events.send(Event::Daemon(Ok(daemon::needs_linger())));
            return;
        }
        if tick % 8 == 7
            && let Some(xshelld) = &xshelld
        {
            let _ = daemon::install(xshelld, config_path);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The chats the session service holds, if it is enabled and running.
fn saved_chats(config: &XshellConfig) -> Vec<Chat> {
    if !config.session_fabric.enabled {
        return Vec::new();
    }
    let Some(socket) = config.session_fabric.resolved_socket() else {
        return Vec::new();
    };
    let Ok(mut client) = xshell_session::SessionClient::connect(&socket, env!("CARGO_PKG_VERSION"))
    else {
        return Vec::new();
    };
    client
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|session| Chat {
            name: session.name,
            model: session.model.model,
            cwd: crate::util::compact_path(&session.cwd),
            last_active_unix_ms: session.last_active_at_unix_ms,
        })
        .collect()
}

/// A name for a new chat that no saved chat has.
fn new_chat_name(chats: &[Chat]) -> String {
    (1..)
        .map(|n| format!("chat-{n}"))
        .find(|name| !chats.iter().any(|chat| chat.name == *name))
        .unwrap_or_else(|| "chat".into())
}

fn ago(unix_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let seconds = now.saturating_sub(unix_ms) / 1000;
    match seconds {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

fn show(
    handle: &tokio::runtime::Handle,
    config_path: &Path,
    app: &mut App,
    first: Action,
) -> Result<Outcome> {
    let mut terminal = RawTerminal::enter()?;
    let report = terminal.query();
    let depth = colour_depth().unwrap_or(if report.truecolor {
        Depth::Truecolor
    } else {
        Depth::Ansi256
    });
    // The terminal's own background, unless XSHELL_WELCOME_BACKGROUND=design
    // asks for the design's near-black.
    let own_background = crate::chat::design_background();
    let background = (own_background && depth != Depth::None).then_some(BACKGROUND);
    // On the terminal's own background, the animations fade into it.
    if !own_background && let Some(Rgb(r, g, b)) = report.background {
        crate::chat::set_terminal_background([r, g, b]);
    }
    let still = std::env::var_os("XSHELL_REDUCED_MOTION")
        .is_some_and(|value| !value.is_empty() && value != "0");
    let mut screen = Screen::new(depth);
    let mut mark = Mark::new(still);
    let mut galaxy = galaxy::Galaxy::new(still);
    let (events, inbox) = mpsc::channel::<Event>();
    // Set to stop waiting for the daemon.
    let mut waiting: Option<std::sync::Arc<std::sync::atomic::AtomicBool>> = None;
    let mut pending = vec![first];
    let mut last = Instant::now();
    let mut size = (0, 0);
    // 20 frames a second, over SSH too (XSHELL_FRAME_MS overrides).
    let frame_every = Duration::from_millis(crate::util::frame_ms(50, 50));
    loop {
        for action in std::mem::take(&mut pending) {
            match action {
                Action::None => {}
                // With saved chats, ⏎ starts a new one rather than the
                // service's default session.
                Action::Start => {
                    return Ok(Outcome::Start(
                        (!app.chats.is_empty()).then(|| new_chat_name(&app.chats)),
                    ));
                }
                Action::Resume(name) => return Ok(Outcome::Start(Some(name))),
                Action::UseProfile(chosen) => {
                    let note = match save::make_default(config_path, &chosen.name) {
                        Ok(()) => format!("Now using {} · the default in your config", chosen.name),
                        Err(error) => format!(
                            "Using {} for now · could not make it the default: {}",
                            chosen.name,
                            probe::one_line(&format!("{error:#}"), 60)
                        ),
                    };
                    pending.push(app.using(chosen, note));
                }
                Action::Quit => return Ok(Outcome::Quit),
                Action::Check(profile) => {
                    let events = events.clone();
                    handle.spawn(async move {
                        let name = profile.name.clone();
                        let status = check(profile).await;
                        let _ = events.send(Event::Checked(name, status));
                    });
                }
                Action::Scan => {
                    let events = events.clone();
                    handle.spawn(async move {
                        let _ = events.send(Event::Scanned(scan_here().await));
                    });
                }
                Action::Discover { endpoint, key } => {
                    let events = events.clone();
                    handle.spawn(async move {
                        let roots = endpoint::candidates(&endpoint);
                        let result = probe::discover(&probe::client(), &roots, key.as_deref())
                            .await
                            .map_err(|error| failure(&error));
                        let _ = events.send(Event::Discovered(result));
                    });
                }
                Action::Configure {
                    auto,
                    high,
                    sessions,
                } => {
                    let events = events.clone();
                    let path = config_path.to_owned();
                    handle.spawn_blocking(move || {
                        let result = configure(&path, auto, high, sessions);
                        let _ = events.send(if sessions {
                            Event::Daemon(result)
                        } else {
                            match result {
                                Ok(_) => return,
                                Err(reason) => Event::NotSaved(reason),
                            }
                        });
                    });
                }
                Action::OpenSettings => {
                    daemon::open_settings();
                    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    waiting = Some(std::sync::Arc::clone(&stop));
                    let events = events.clone();
                    let path = config_path.to_owned();
                    std::thread::spawn(move || wait_for_daemon(&path, &stop, &events));
                }
                Action::StopWaiting { auto, high } => {
                    if let Some(stop) = waiting.take() {
                        stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    pending.push(Action::Configure {
                        auto,
                        high,
                        sessions: false,
                    });
                }
                Action::Linger(password) => {
                    let events = events.clone();
                    handle.spawn_blocking(move || {
                        let _ = events.send(Event::Lingered(daemon::enable_linger(&password)));
                    });
                }
                Action::Finish { found, model, key } => {
                    let events = events.clone();
                    let path = config_path.to_owned();
                    let default = !app.adding();
                    handle.spawn(async move {
                        let result = finish(path, default, *found, model, key)
                            .await
                            .map_err(|error| failure(&error));
                        let _ = events.send(Event::Finished(result));
                    });
                }
            }
        }
        while let Ok(event) = inbox.try_recv() {
            match event {
                Event::Daemon(result) => {
                    if let Some(setup) = &mut app.setup {
                        setup.daemon_started(result);
                    }
                }
                Event::NotSaved(reason) => {
                    if let Some(setup) = &mut app.setup {
                        setup.note = Some(reason);
                    }
                }
                Event::Lingered(result) => {
                    if let Some(setup) = &mut app.setup {
                        setup.lingered(result);
                    }
                }
                Event::Checked(name, status) => app.checked(&name, status),
                Event::Discovered(result) => app.discovered(result),
                Event::Scanned(servers) => app.scanned(servers),
                Event::Finished(result) => app.finished(result),
            }
        }
        if app.added.is_some() {
            return Ok(Outcome::Start(None));
        }
        if app.online() {
            mark.set_colour(1.0);
            // The galaxy follows once the red wave has crossed the mark.
            if mark.fired() {
                galaxy.grow();
            }
        } else {
            mark.set_colour(0.0);
            galaxy.fade();
        }
        let dt = last.elapsed().as_secs_f32().min(0.25);
        last = Instant::now();
        mark.tick(dt);
        galaxy.tick(dt);
        let now = terminal.size();
        if now != size {
            size = now;
            screen.invalidate();
        }
        let mut frame = Frame::new(size.0, size.1, background);
        draw(&mut frame, app, &mut mark, &galaxy, depth);
        terminal.write(&screen.render(&frame));
        for key in terminal.keys(frame_every) {
            pending.push(app.key(key));
        }
    }
}

enum Line {
    Text(Vec<(String, Style)>),
    /// A block of left-aligned lines, centred as a whole.
    Block(Vec<Vec<(String, Style)>>),
    Art,
    Gap,
}

fn span(text: impl Into<String>, style: Style) -> (String, Style) {
    (text.into(), style)
}

fn tokens(count: usize) -> String {
    if count >= 1024 && count.is_multiple_of(1024) {
        format!("{}K", count / 1024)
    } else if count >= 1000 {
        format!("{}K", (count + 500) / 1000)
    } else {
        count.to_string()
    }
}

fn keys(pairs: &[(&str, &str)]) -> Vec<(String, Style)> {
    let mut spans = Vec::new();
    for (index, (key, what)) in pairs.iter().enumerate() {
        if index > 0 {
            spans.push(span("   ", Style::default()));
        }
        // The key names in the terminal's own colour.
        spans.push(span(*key, Style::default()));
        spans.push(span(format!(" {what}"), Style::fg(GREY)));
    }
    spans
}

fn status_lines(app: &App) -> Vec<Line> {
    let Some(profile) = &app.profile else {
        return Vec::new();
    };
    // The chat's model dot: red when the model answers, grey otherwise.
    let (dot, kind) = match &app.status {
        Status::Checking => (DOT_GREY, None),
        Status::Online {
            missing: false,
            kind,
            ..
        } => (CRIMSON, Some(*kind)),
        Status::Online { kind, .. } => (DOT_GREY, Some(*kind)),
        Status::Offline(_) => (DOT_GREY, None),
    };
    // The server goes last on the status line.
    let server = kind.map_or_else(
        || profile.name.clone(),
        |kind| format!("{} ({})", profile.name, kind.label()),
    );
    let mut line = vec![span("●", Style::fg(dot)), span(" ", Style::default())];
    line.extend(red_spans(&profile.model));
    let mut lines = vec![Line::Text(line)];
    let status = match &app.status {
        Status::Checking => format!("Checking {}…", profile.base_url),
        Status::Offline(reason) => format!("Offline · {reason} · {server}"),
        Status::Online { missing: true, .. } => {
            format!(
                "Online · the server has no model {} · {server}",
                profile.model
            )
        }
        Status::Online { latency, info, .. } => {
            let mut parts = vec!["Online".to_owned(), format!("{} ms", latency.as_millis())];
            let using = profile
                .context_tokens
                .or(info.running_context.as_ref().map(|reported| reported.value));
            let max = info.max_context.as_ref().map(|reported| reported.value);
            match (using, max) {
                (Some(using), Some(max)) if using < max => {
                    parts.push(format!("{} context of {}", tokens(using), tokens(max)));
                }
                (Some(window), _) | (None, Some(window)) => {
                    parts.push(format!("{} context", tokens(window)));
                }
                _ => {}
            }
            for (flag, name) in [
                (&info.thinking, "thinking"),
                (&info.tools, "tools"),
                (&info.vision, "vision"),
            ] {
                if flag.as_ref().is_some_and(|reported| reported.value) {
                    parts.push(name.into());
                }
            }
            parts.push(server);
            parts.join(" · ")
        }
    };
    let tone = match app.status {
        Status::Offline(_) => Style::fg(RED),
        _ => Style::fg(GREY),
    };
    lines.push(Line::Text(vec![span(status, tone)]));
    let footer = match &app.saved {
        Some(saved) => span(saved.clone(), Style::fg(GREY).italic()),
        None => span(profile.base_url.clone(), Style::fg(GREY).italic()),
    };
    lines.push(Line::Text(vec![footer]));
    lines
}

/// One question of the setup: its name, what it means, and the answer —
/// both choices while it is asked, the one chosen once answered.
fn question(name: &str, meaning: &str, asked: bool, choice: bool) -> Vec<(String, Style)> {
    let mut line = vec![
        span(
            format!("{name:<15}"),
            if asked {
                Style::default()
            } else {
                Style::fg(GREY)
            },
        ),
        span(format!("{meaning:<44}"), Style::fg(GREY)),
    ];
    if asked {
        let (yes, no) = if choice {
            (Style::fg(GOLD).bold(), Style::fg(DIM))
        } else {
            (Style::fg(DIM), Style::fg(GOLD).bold())
        };
        line.push(span(if choice { "› yes" } else { "  yes" }, yes));
        line.push(span(if choice { "    no" } else { "  › no" }, no));
    } else {
        // As wide as the choices, so the block does not move once answered.
        line.push(span(
            if choice { "  yes      " } else { "  no       " },
            Style::default(),
        ));
    }
    line
}

/// The setup in place of the model's details: the model on one line, then
/// the questions so far, then the step under way.
fn setup_lines(lines: &mut Vec<Line>, setup: &Setup, profile: &Profile) {
    let mut block = Vec::new();
    // The model that answered, left-aligned with the questions.
    let mut model = vec![span("●", Style::fg(CRIMSON)), span(" ", Style::default())];
    model.extend(red_spans(&probe::one_line(&profile.model, 40)));
    model.push(span(
        format!("  connected · {}", profile.name),
        Style::fg(GREY),
    ));
    block.push(model);
    block.push(Vec::new());
    let order = [
        (
            Step::Auto,
            "Auto mode",
            "run the agent's commands without asking",
        ),
        (
            Step::Security,
            "High security",
            "ask before every command, even in auto",
        ),
        (
            Step::Sessions,
            "Sessions",
            "keep chats running in xshelld, the daemon",
        ),
    ];
    let reached = match setup.step {
        Step::Auto => 0,
        Step::Security => 1,
        Step::Sessions => 2,
        _ => 3,
    };
    for (index, (_, name, meaning)) in order.iter().enumerate() {
        if index > reached {
            break;
        }
        let asked = index == reached;
        let answer = match index {
            _ if asked => setup.choice,
            0 => setup.auto,
            1 => setup.high,
            _ => setup.sessions,
        };
        block.push(question(name, meaning, asked, answer));
    }
    let dots = ".".repeat(1 + (setup.since.elapsed().as_millis() / 400 % 3) as usize);
    let mut keys_line: Vec<(&str, &str)> = Vec::new();
    match &setup.step {
        Step::Auto | Step::Security | Step::Sessions => {
            keys_line.extend([("esc", "skip"), ("←→", "change"), ("⏎", "accept")]);
        }
        Step::Starting => {
            block.push(Vec::new());
            block.push(vec![span(
                format!("Starting xshelld{dots}"),
                Style::fg(GREY),
            )]);
            keys_line.push(("esc", "go on without sessions"));
        }
        Step::Blocked(reason) => {
            block.push(Vec::new());
            block.push(vec![span(
                "macOS has not let xshelld run in the background yet.",
                Style::default(),
            )]);
            block.push(vec![span(
                "Switch it on in System Settings › General › Login Items.",
                Style::default(),
            )]);
            block.push(vec![span(
                probe::one_line(reason, 70),
                Style::fg(DIM).italic(),
            )]);
            keys_line.extend([("esc", "go on without sessions"), ("⏎", "open settings")]);
        }
        Step::Waiting => {
            block.push(Vec::new());
            block.push(vec![span(
                format!("Waiting for xshelld{dots}"),
                Style::fg(GOLD),
            )]);
            block.push(vec![span(
                "Switch xshelld on under Allow in the Background.",
                Style::fg(GREY),
            )]);
            block.push(vec![span(
                "xshell goes on by itself once it runs.",
                Style::fg(GREY),
            )]);
            keys_line.push(("esc", "go on without sessions"));
        }
        Step::Failed(reason) => {
            block.push(Vec::new());
            block.push(vec![span("xshelld did not start.", Style::fg(RED))]);
            block.push(vec![span(probe::one_line(reason, 70), Style::fg(GREY))]);
            keys_line.extend([("esc", "go on without sessions"), ("⏎", "try again")]);
        }
        Step::Password | Step::Lingering => {
            block.push(Vec::new());
            block.push(vec![span("✓ xshelld is running", Style::fg(GREY))]);
            block.push(vec![span(
                "Keep it running after you log out? That needs sudo once:",
                Style::default(),
            )]);
            block.push(vec![span(
                format!(
                    "loginctl enable-linger {}",
                    std::env::var("USER").unwrap_or_default()
                ),
                Style::fg(GREY),
            )]);
            block.push(Vec::new());
            let mut field = vec![
                span("Password  ", Style::default()),
                span("•".repeat(setup.password.chars().count()), Style::default()),
            ];
            if setup.step == Step::Lingering {
                field.push(span(format!("  checking{dots}"), Style::fg(GREY)));
            } else {
                field.push(span("▌", Style::fg(GOLD)));
            }
            block.push(field);
            if let Some(note) = &setup.note {
                block.push(vec![span(note.clone(), Style::fg(RED))]);
            }
            keys_line.extend([("esc", "skip"), ("⏎", "enable")]);
        }
        Step::Done => {
            block.push(Vec::new());
            let mut done = vec![span("✓ ", Style::fg(CRIMSON).bold())];
            done.push(span(
                match (setup.sessions && setup.daemon, setup.linger) {
                    (true, true) => "All set · xshelld runs your sessions, after logout too",
                    (true, false) => "All set · xshelld runs your sessions",
                    _ => "All set · sessions are off, //new still starts a fresh chat",
                },
                Style::default(),
            ));
            block.push(done);
            if let Some(note) = &setup.note {
                block.push(vec![span(probe::one_line(note, 80), Style::fg(RED))]);
            }
            keys_line.extend([("ctrl-c", "quit"), ("⏎", "new chat")]);
        }
    }
    lines.push(Line::Block(block));
    lines.push(Line::Gap);
    lines.push(Line::Text(keys(&keys_line)));
}

fn form_lines(app: &App) -> Vec<Line> {
    let form = &app.form;
    let found_kind = form.found.as_ref().map(|found| found.kind);
    let mut block = Vec::new();
    for (field, label) in [
        (Field::Endpoint, "Endpoint"),
        (Field::Model, "Model"),
        (Field::Key, "API key"),
    ] {
        let focused = app.field == field && form.busy.is_none();
        let mut line = if focused {
            vec![
                span("› ", Style::fg(GOLD).bold()),
                span(format!("{label:<10}"), Style::default()),
            ]
        } else {
            vec![
                span("  ", Style::default()),
                span(format!("{label:<10}"), Style::fg(DIM)),
            ]
        };
        let value = match field {
            Field::Endpoint => form.endpoint.clone(),
            Field::Model => form.model.clone(),
            Field::Key => "•".repeat(form.key.chars().count().min(24)),
        };
        line.push(span(
            value.clone(),
            if focused {
                Style::default()
            } else {
                Style::fg(Rgb(185, 185, 185))
            },
        ));
        if focused {
            line.push(span(
                " ",
                Style {
                    bg: Some(Rgb(225, 225, 225)),
                    ..Style::default()
                },
            ));
        }
        let hint = match field {
            Field::Endpoint if value.is_empty() => {
                "localhost, a LAN or Tailscale address, or a URL"
            }
            Field::Model
                if focused
                    && form
                        .found
                        .as_ref()
                        .is_some_and(|found| found.models.len() > 1) =>
            {
                "   ⏎ to use · tab for others"
            }
            Field::Key if found_kind == Some(probe::ServerKind::Ollama) => "not used by Ollama",
            Field::Key if value.is_empty() => "optional · stored in ~/.config/xshell/keys",
            _ => "",
        };
        if !hint.is_empty() {
            let gap = if value.is_empty() && !focused {
                ""
            } else {
                " "
            };
            line.push(span(format!("{gap}{hint}"), Style::fg(DIM).italic()));
        }
        block.push(line);
        // The model list, under the model while it is chosen.
        if field == Field::Model
            && focused
            && let Some(found) = &form.found
            && found.models.len() > 1
        {
            const SHOWN: usize = 6;
            let first = form.choice.saturating_sub(SHOWN - 1);
            for (index, model) in found.models.iter().enumerate().skip(first).take(SHOWN) {
                let chosen = index == form.choice;
                block.push(vec![
                    span("            ", Style::default()),
                    if chosen {
                        span(format!("▸ {model}"), Style::default())
                    } else {
                        span(format!("  {model}"), Style::fg(GREY))
                    },
                ]);
            }
            let more = found.models.len().saturating_sub(first + SHOWN);
            if more > 0 {
                block.push(vec![span(
                    format!("              … {more} more"),
                    Style::fg(DIM).italic(),
                )]);
            }
        }
    }
    block.push(Vec::new());
    let scan_note = match &form.scan {
        app::Scan::Scanning if form.endpoint.is_empty() => Some(span(
            "Looking for model servers on this machine…",
            Style::fg(GREY).italic(),
        )),
        app::Scan::Done(servers)
            if servers.is_empty() && form.found.is_none() && form.note.is_none() =>
        {
            block.push(vec![
                span("  ", Style::default()),
                span(
                    "No inference server found on this machine · type an address",
                    Style::fg(AMBER),
                ),
            ]);
            Some(span(
                "Looked for Ollama, LM Studio, llama.cpp, vLLM, SGLang and OpenAI-compatible runners",
                Style::fg(GREY).italic(),
            ))
        }
        _ => None,
    };
    let note = match (&form.busy, &form.note, scan_note) {
        (Some(busy), _, _) => span(busy.clone(), Style::fg(AMBER)),
        (None, None, Some(scan)) => scan,
        (None, Some((note, true)), _) => span(note.clone(), Style::fg(RED)),
        (None, Some((note, false)), _) => span(note.clone(), Style::fg(GREY)),
        (None, None, None) => span("", Style::default()),
    };
    block.push(vec![span("  ", Style::default()), note]);
    vec![Line::Block(block)]
}

fn draw(frame: &mut Frame, app: &App, mark: &mut Mark, galaxy: &galaxy::Galaxy, depth: Depth) {
    // Which colour mode the terminal got, faintly, to tell terminals apart.
    let mode = match depth {
        Depth::Truecolor => "24-bit colour",
        Depth::Ansi256 => "256 colours",
        Depth::None => "no colour",
    };
    if frame.height > 2 && frame.width > mode.len() + 2 {
        frame.text(
            (frame.width - mode.len() - 1) as isize,
            (frame.height - 1) as isize,
            mode,
            Style::fg(Rgb(70, 70, 76)),
        );
    }
    let online = app.online();
    let mut title = vec![span(
        if app.adding() {
            "Add a model to "
        } else {
            "Welcome to "
        },
        Style::default(),
    )];
    if online {
        title.extend(red_spans("xshell"));
    } else {
        title.push(span("xshell", Style::default()));
    }
    let mut lines = vec![
        Line::Text(title),
        Line::Gap,
        Line::Art,
        Line::Gap,
        Line::Text(vec![span(
            format!("Civilian version  v{}", env!("CARGO_PKG_VERSION")),
            Style::fg(GREY),
        )]),
        Line::Text(vec![span(
            "per aspera ad astra",
            Style::fg(Rgb(134, 130, 125)).italic(),
        )]),
        Line::Gap,
    ];
    match app.view {
        View::Unconnected => {
            lines.push(Line::Text(vec![span(
                "No model configured.",
                Style::default(),
            )]));
            lines.push(Line::Text(vec![span(
                "Would you like to configure a model?",
                Style::default(),
            )]));
            lines.push(Line::Gap);
            let mut pairs = vec![("esc", "skip")];
            if !app.chats.is_empty() {
                pairs.push(("r", "resume"));
            }
            if !app.profiles.is_empty() {
                pairs.push(("m", "models"));
            }
            pairs.push(("⏎", "configure"));
            lines.push(Line::Text(keys(&pairs)));
        }
        View::Connected if app.in_setup() => {
            if let (Some(setup), Some(profile)) = (&app.setup, &app.profile) {
                setup_lines(&mut lines, setup, profile);
            }
        }
        View::Connected => {
            lines.extend(status_lines(app));
            lines.push(Line::Gap);
            let mut pairs = vec![("ctrl-c", "quit"), ("c", "recheck")];
            if app.profiles.len() > 1 {
                pairs.push(("m", "models"));
            }
            pairs.push(("a", "add model"));
            if !app.chats.is_empty() {
                pairs.push(("r", "resume"));
            }
            pairs.push(("⏎", "new chat"));
            lines.push(Line::Text(keys(&pairs)));
        }
        View::Models => {
            lines.push(Line::Text(vec![span("Saved models", Style::default())]));
            lines.push(Line::Gap);
            let mut block = Vec::new();
            let first = app.model_pick.saturating_sub(7);
            let current = app.profile.as_ref().map(|profile| profile.name.as_str());
            for (index, saved) in app.profiles.iter().enumerate().skip(first).take(8) {
                let chosen = index == app.model_pick;
                let mut line = if chosen {
                    vec![span("› ", Style::fg(GOLD).bold())]
                } else {
                    vec![span("  ", Style::default())]
                };
                line.push(span(
                    format!("{:<14}", probe::one_line(&saved.name, 14)),
                    if chosen {
                        Style::default()
                    } else {
                        Style::fg(Rgb(160, 160, 166))
                    },
                ));
                line.push(span(
                    format!(
                        "  {:<30}  {}",
                        probe::one_line(&saved.model, 30),
                        probe::one_line(endpoint::host(&saved.base_url), 22)
                    ),
                    Style::fg(GREY),
                ));
                if Some(saved.name.as_str()) == current {
                    line.push(span("  · in use", Style::fg(DIM).italic()));
                }
                block.push(line);
            }
            lines.push(Line::Block(block));
            lines.push(Line::Gap);
            lines.push(Line::Text(keys(&[
                ("esc", "back"),
                ("↑↓", "choose"),
                ("⏎", "use"),
            ])));
        }
        View::Resume => {
            lines.push(Line::Text(vec![span("Resume a chat", Style::default())]));
            lines.push(Line::Gap);
            let mut block = Vec::new();
            // Keep the chosen chat in a window of eight.
            let first = app.pick.saturating_sub(7);
            for (index, chat) in app.chats.iter().enumerate().skip(first).take(8) {
                let chosen = index == app.pick;
                let mut line = if chosen {
                    vec![span("› ", Style::fg(GOLD).bold())]
                } else {
                    vec![span("  ", Style::default())]
                };
                let name = format!("{:<16}", probe::one_line(&chat.name, 16));
                line.push(span(
                    name,
                    if chosen {
                        Style::default()
                    } else {
                        Style::fg(Rgb(160, 160, 166))
                    },
                ));
                line.push(span(
                    format!(
                        "  {:<16}  {:<20}  {}",
                        probe::one_line(&chat.model, 16),
                        probe::one_line(&chat.cwd, 20),
                        ago(chat.last_active_unix_ms)
                    ),
                    Style::fg(GREY),
                ));
                block.push(line);
            }
            lines.push(Line::Block(block));
            lines.push(Line::Gap);
            lines.push(Line::Text(keys(&[
                ("esc", "back"),
                ("↑↓", "choose"),
                ("⏎", "resume"),
            ])));
        }
        View::AddModel => {
            lines.extend(form_lines(app));
            lines.push(Line::Text(keys(&[
                ("esc", "back"),
                ("↑↓", "move"),
                ("tab", "models"),
                ("⏎", "next"),
            ])));
        }
    }
    let height_of = |lines: &[Line]| -> usize {
        lines
            .iter()
            .map(|line| match line {
                Line::Art => logo::ROWS,
                Line::Block(block) => block.len(),
                _ => 1,
            })
            .sum()
    };
    // Too short: drop the mark, then the version and motto.
    if height_of(&lines) > frame.height {
        lines.drain(1..3);
    }
    if height_of(&lines) > frame.height {
        lines.drain(1..4);
    }
    let mut y = ((frame.height as isize - height_of(&lines) as isize) / 2).max(0);
    for line in &lines {
        match line {
            Line::Gap => y += 1,
            Line::Text(spans) => {
                frame.centred(y, spans);
                y += 1;
            }
            Line::Block(block) => {
                let width = block
                    .iter()
                    .map(|line| {
                        line.iter()
                            .map(|(text, _)| text.chars().count())
                            .sum::<usize>()
                    })
                    .max()
                    .unwrap_or(0)
                    .max(60);
                let x = ((frame.width as isize - width as isize) / 2).max(0);
                for spans in block {
                    let mut column = x;
                    for (text, style) in spans {
                        column = frame.text(column, y, text, *style);
                    }
                    y += 1;
                }
            }
            Line::Art => {
                draw_art(frame, y, mark, galaxy, depth);
                y += logo::ROWS as isize;
            }
        }
    }
}

fn draw_art(frame: &mut Frame, top: isize, mark: &mut Mark, galaxy: &galaxy::Galaxy, depth: Depth) {
    let drawn = mark.draw();
    let wide = frame.width >= galaxy::W;
    let art_width = if wide { galaxy::W } else { logo::W };
    let mark_x = if wide { (galaxy::W - logo::W) / 2 } else { 0 };
    let (mut px, front): (Vec<Px>, Vec<bool>) = if wide && galaxy.visible() {
        galaxy.draw_with_front()
    } else {
        (
            vec![None; art_width * logo::H],
            vec![false; art_width * logo::H],
        )
    };
    let galaxy_px = px.clone();
    // A drop shadow down and to the left of the mark, in two steps: over
    // the galaxy the stars darken toward a deep gold; bare sky is left as
    // it is. The outer step is fainter. Only the letter casts it.
    let casts =
        |x: usize, y: usize| drawn.px[y * logo::W + x].is_some_and(|p| p[0] + p[1] + p[2] > 150.0);
    // Where the mark's pixel (x, y) lands moved `dx` left and `dy` down, in
    // the art, unless the mark itself is there.
    let shadow_at = |x: usize, y: usize, dx: usize, dy: usize| -> Option<usize> {
        let (sy, ax) = (y + dy, (mark_x + x).checked_sub(dx)?);
        if sy >= logo::H || ax >= art_width {
            return None;
        }
        let covered =
            ax >= mark_x && ax - mark_x < logo::W && drawn.px[sy * logo::W + ax - mark_x].is_some();
        (!covered).then_some(sy * art_width + ax)
    };
    for (step, behind_keep) in [(2usize, 0.5f32), (1, 0.22)] {
        for y in 0..logo::H {
            for x in 0..logo::W {
                if !casts(x, y) {
                    continue;
                }
                let Some(at) = shadow_at(x, y, step, step) else {
                    continue;
                };
                // Only stars behind the mark darken: nothing is drawn on
                // bare sky, where shadow pixels read as trails.
                if let Some(behind) = px[at] {
                    let dark = behind.map(|channel| channel * behind_keep);
                    px[at] = Some(logo::lerp(
                        dark,
                        [90.0, 58.0, 0.0].map(|c| c * behind_keep),
                        0.35,
                    ));
                }
            }
        }
    }
    // Once coloured, a few rainbow pixels flicker at the shadow's outer
    // edge, like the colour wipe's glitch.
    if mark.colour() > 0.5 {
        let frame = (mark.now() * 4.0) as i32;
        for y in 0..logo::H {
            for x in 0..logo::W {
                if !casts(x, y) {
                    continue;
                }
                let Some(at) = shadow_at(x, y, 3, 2) else {
                    continue;
                };
                // Over stars only: on bare sky they would trail the letter.
                if px[at].is_none() {
                    continue;
                }
                let roll = logo::hash(x as i32 * 7 + 3, y as i32 * 11 + 5, frame);
                if roll % 1000 < 35 {
                    let hue = ((roll >> 10) % 360) as f32 / 360.0 + mark.now() / 10.0;
                    px[at] = Some(rainbow(hue));
                }
            }
        }
    }
    for y in 0..logo::H {
        for x in 0..logo::W {
            if let Some(p) = drawn.px[y * logo::W + x] {
                px[y * art_width + mark_x + x] = Some(p);
            }
        }
    }
    // As the galaxy grows in it veils the x, then fades back behind it.
    let veil = if wide { galaxy.veil() } else { 0.0 };
    if veil > 0.01 {
        for y in 0..logo::H {
            for x in 0..logo::W {
                let at = y * art_width + mark_x + x;
                if let (Some(mark_px), Some(star)) = (drawn.px[y * logo::W + x], galaxy_px[at]) {
                    px[at] = Some(logo::lerp(mark_px, star, veil));
                }
            }
        }
    }
    // The coloured specks on the near side of the disc pass in front of the x.
    for (at, near) in front.iter().enumerate() {
        if *near && let Some(star) = galaxy_px[at] {
            px[at] = Some(star);
        }
    }
    let left = (frame.width as isize - art_width as isize) / 2;
    for row in 0..logo::ROWS {
        let shift = drawn
            .shift
            .filter(|(shifted, _)| *shifted == row)
            .map_or(0, |(_, by)| by);
        for col in 0..art_width {
            let x = left + col as isize;
            let y = top + row as isize;
            // A glitch shifts the mark's columns of this row sideways.
            let in_mark = col >= mark_x && col < mark_x + logo::W;
            let source = if in_mark && shift != 0 {
                let from = col as isize - shift;
                if from < mark_x as isize || from >= (mark_x + logo::W) as isize {
                    continue;
                }
                from as usize
            } else {
                col
            };
            if in_mark && let Some((glyph, colour)) = drawn.glyphs[row * logo::W + source - mark_x]
            {
                frame.set(x, y, glyph, Style::fg(rgb(colour)));
                continue;
            }
            let upper = px[row * 2 * art_width + source];
            let lower = px[(row * 2 + 1) * art_width + source];
            half_block(frame, x, y, upper, lower, depth);
        }
    }
}

/// A bright, fully saturated colour around the colour wheel.
fn rainbow(hue: f32) -> [f32; 3] {
    let h = hue.rem_euclid(1.0) * 6.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    [r * 255.0, g * 255.0, b * 255.0]
}

fn half_block(frame: &mut Frame, x: isize, y: isize, upper: Px, lower: Px, depth: Depth) {
    if depth == Depth::None {
        let lit = |p: Px| p.is_some_and(|p| p[0] + p[1] + p[2] > 180.0);
        let ch = match (lit(upper), lit(lower)) {
            (true, true) => '█',
            (true, false) => '▀',
            (false, true) => '▄',
            (false, false) => return,
        };
        frame.set(x, y, ch, Style::default());
        return;
    }
    match (upper, lower) {
        (Some(upper), Some(lower)) => frame.set(
            x,
            y,
            '▀',
            Style {
                fg: Some(rgb(upper)),
                bg: Some(rgb(lower)),
                ..Style::default()
            },
        ),
        (Some(upper), None) => frame.set(x, y, '▀', Style::fg(rgb(upper))),
        (None, Some(lower)) => frame.set(x, y, '▄', Style::fg(rgb(lower))),
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setup_step_draws_at_every_size() {
        let mut mark = Mark::new(false);
        let galaxy = galaxy::Galaxy::new(false);
        let mut app = app(true);
        app.view = View::Connected;
        app.status = Status::Online {
            latency: Duration::from_millis(9),
            kind: probe::ServerKind::Ollama,
            info: probe::ModelInfo::default(),
            missing: false,
        };
        for step in [
            Step::Auto,
            Step::Security,
            Step::Sessions,
            Step::Starting,
            Step::Blocked("Bootstrap failed: 5: Input/output error".into()),
            Step::Waiting,
            Step::Failed("xshelld is not installed".into()),
            Step::Password,
            Step::Lingering,
            Step::Done,
        ] {
            app.setup = Some(Setup {
                step: step.clone(),
                note: Some("That password was not accepted. Try again.".into()),
                ..Setup::default()
            });
            assert!(app.in_setup());
            for (w, h) in [(1, 1), (20, 5), (40, 12), (80, 24), (120, 40)] {
                let mut frame = Frame::new(w, h, Some(BACKGROUND));
                draw(&mut frame, &app, &mut mark, &galaxy, Depth::Truecolor);
                if (w, h) == (120, 40) {
                    let shown = text(&frame);
                    // The model's details give way to one line.
                    assert!(shown.contains("● qwen3:8b  connected · gpu-box"), "{shown}");
                    assert!(!shown.contains("Online"), "{shown}");
                }
            }
        }
    }

    fn app(view_profile: bool) -> App {
        let profile = view_profile.then(|| Profile {
            name: "gpu-box".into(),
            provider: "ollama".into(),
            model: "qwen3:8b".into(),
            base_url: "http://100.101.7.3:11434".into(),
            context_tokens: Some(40960),
            key: None,
        });
        let chats = vec![Chat {
            name: "default".into(),
            model: "qwen3:8b".into(),
            cwd: "~/Projects/xshell".into(),
            last_active_unix_ms: 0,
        }];
        App::new(profile, chats).0
    }

    fn text(frame: &Frame) -> String {
        let mut out = String::new();
        for y in 0..frame.height {
            for x in 0..frame.width {
                out.push(frame.get(x, y).unwrap().ch);
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn every_state_draws_at_every_size() {
        let mut mark = Mark::new(false);
        let mut galaxy = galaxy::Galaxy::new(false);
        galaxy.grow();
        for _ in 0..30 {
            mark.tick(0.1);
            galaxy.tick(0.1);
        }
        for profile in [false, true] {
            let mut app = app(profile);
            for view in [
                View::Unconnected,
                View::Connected,
                View::AddModel,
                View::Resume,
                View::Models,
            ] {
                app.view = view;
                for (w, h) in [
                    (1, 1),
                    (2, 3),
                    (20, 5),
                    (40, 12),
                    (63, 25),
                    (80, 24),
                    (120, 40),
                ] {
                    for depth in [Depth::Truecolor, Depth::Ansi256, Depth::None] {
                        let mut frame = Frame::new(w, h, Some(BACKGROUND));
                        draw(&mut frame, &app, &mut mark, &galaxy, depth);
                        let mut screen = Screen::new(depth);
                        screen.render(&frame);
                    }
                }
            }
        }
    }

    #[test]
    fn the_connected_screen_says_what_answered() {
        let mut app = app(true);
        app.status = Status::Online {
            latency: Duration::from_millis(18),
            kind: probe::ServerKind::Ollama,
            info: probe::ModelInfo {
                max_context: Some(probe::Reported {
                    value: 131072,
                    source: "test",
                }),
                thinking: Some(probe::Reported {
                    value: true,
                    source: "test",
                }),
                tools: Some(probe::Reported {
                    value: true,
                    source: "test",
                }),
                ..probe::ModelInfo::default()
            },
            missing: false,
        };
        let mut frame = Frame::new(100, 30, None);
        draw(
            &mut frame,
            &app,
            &mut Mark::new(true),
            &galaxy::Galaxy::new(true),
            Depth::Truecolor,
        );
        let shown = text(&frame);
        assert!(
            shown.contains(
                "Online · 18 ms · 40K context of 128K · thinking · tools · gpu-box (Ollama)"
            ),
            "{shown}"
        );
        assert!(shown.contains("● qwen3:8b"));
        assert!(shown.contains("ctrl-c quit   c recheck   a add model   r resume   ⏎ new chat"));
    }

    #[test]
    fn the_unconnected_screen_offers_setup() {
        let mut frame = Frame::new(80, 30, None);
        draw(
            &mut frame,
            &app(false),
            &mut Mark::new(true),
            &galaxy::Galaxy::new(true),
            Depth::Ansi256,
        );
        let shown = text(&frame);
        assert!(shown.contains("No model configured."));
        assert!(shown.contains("esc skip   r resume   ⏎ configure"));
        assert!(shown.contains('▀') || shown.contains('▄'));
    }

    #[test]
    fn token_counts_are_short() {
        assert_eq!(tokens(131072), "128K");
        assert_eq!(tokens(40960), "40K");
        assert_eq!(tokens(200000), "200K");
        assert_eq!(tokens(512), "512");
    }
}
