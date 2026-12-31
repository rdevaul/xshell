//! Saving a model found on the welcome screen as a profile in
//! `config.toml`, and making it the default. The rest of the file is kept
//! as it is, comments included. A key goes in its own file, never in the
//! configuration.

use super::endpoint;
use super::probe::{Discovery, ModelInfo, ServerKind};
use crate::config::XshellConfig;
use anyhow::{Context, Result, bail};
use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The window to use when Ollama reports none in use: Ollama's own default
/// (often 4K) cuts most agent turns short.
const OLLAMA_DEFAULT_WINDOW: usize = 32768;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub name: String,
    pub path: PathBuf,
}

/// The settings a profile gets from what the server reported.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    pub lines: Vec<String>,
    pub context_tokens: Option<usize>,
}

fn quote(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

pub fn settings(kind: ServerKind, info: &ModelInfo) -> Settings {
    let mut lines = Vec::new();
    let mut context = None;
    if let Some(running) = &info.running_context {
        let of = info
            .max_context
            .as_ref()
            .filter(|max| max.value != running.value)
            .map(|max| format!(" (the model takes up to {})", max.value))
            .unwrap_or_default();
        lines.push(format!(
            "# The window the server runs the model with, from {}{of}.",
            running.source
        ));
        context = Some(running.value);
    } else if kind == ServerKind::Ollama {
        let window = info
            .max_context
            .as_ref()
            .map_or(8192, |max| max.value.min(OLLAMA_DEFAULT_WINDOW));
        let of = info
            .max_context
            .as_ref()
            .map(|max| format!("; the model takes up to {} ({})", max.value, max.source))
            .unwrap_or_default();
        lines.push(format!(
            "# Ollama reported no window in use, so xshell runs the model with this one \
(sent as num_ctx){of}."
        ));
        context = Some(window);
    } else if let Some(max) = &info.max_context {
        lines.push(format!(
            "# The model's context window, from {}.",
            max.source
        ));
        context = Some(max.value);
    }
    if let Some(context) = context {
        lines.push(format!("context_tokens = {context}"));
        let (reserve, why) = match &info.max_output {
            Some(max) if max.value < context / 4 => {
                (max.value, format!("the reply limit, from {}", max.source))
            }
            _ => (
                (context / 8).clamp(1024, 8192),
                "an eighth of the window, held back for the reply".to_owned(),
            ),
        };
        lines.push(format!("# {}{}.", why[..1].to_uppercase(), &why[1..]));
        lines.push(format!("reserve_output_tokens = {reserve}"));
    }
    if kind.provider() != "ollama"
        && let Some(max) = &info.max_output
    {
        lines.push(format!("# The longest reply, from {}.", max.source));
        lines.push(format!("max_output_tokens = {}", max.value));
    }
    if let Some(vision) = &info.vision {
        lines.push(format!("# Images, from {}.", vision.source));
        lines.push(format!("vision = {}", vision.value));
    }
    if let Some(thinking) = info.thinking.as_ref().filter(|thinking| thinking.value) {
        // Most people run local models, which do better thinking hard. The
        // level also sets the reasoning effort, so no effort is written.
        lines.push(format!(
            "# The model can think, from {}. //think changes it per session.",
            thinking.source
        ));
        lines.push("think = \"high\"".into());
    } else if kind.provider() == "openai"
        && let Some(effort) = info.effort.as_ref().filter(|effort| effort.value)
    {
        lines.push(format!(
            "# The endpoint takes a reasoning effort, from {}.",
            effort.source
        ));
        lines.push("effort = \"medium\"".into());
    }
    Settings {
        lines,
        context_tokens: context,
    }
}

/// A profile name for the server: its machine name, or what it is.
pub fn base_name(server: &Discovery) -> String {
    let host = endpoint::host(&server.root).to_ascii_lowercase();
    let slug = |text: &str| -> String {
        let mut out = String::new();
        for ch in text.chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch);
            } else if !out.ends_with('-') {
                out.push('-');
            }
        }
        out.trim_matches('-').to_owned()
    };
    let kind = slug(&server.kind.label().to_ascii_lowercase()).replace('-', "");
    match server.kind {
        ServerKind::OpenAi => return "openai".into(),
        ServerKind::Anthropic => return "anthropic".into(),
        ServerKind::OpenRouter => return "openrouter".into(),
        _ => {}
    }
    if host == "localhost" || host.starts_with("127.") || host == "::1" {
        return kind;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return format!("{kind}-{}", ip.octets()[3]);
    }
    let first = host.split('.').next().unwrap_or(&host);
    let name = slug(first);
    if name.is_empty() { kind } else { name }
}

fn unique(base: &str, taken: &[String]) -> String {
    if !taken.iter().any(|name| name == base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken.contains(name))
        .unwrap_or_else(|| base.to_owned())
}

/// Replace or add the top-level `default_model`.
pub fn set_default(source: &str, name: &str) -> String {
    let line = format!("default_model = {}", quote(name));
    let mut out = String::new();
    let mut done = false;
    let mut in_tables = false;
    for text in source.split_inclusive('\n') {
        let trimmed = text.trim_start();
        if trimmed.starts_with('[') {
            in_tables = true;
        }
        if !in_tables && !done && trimmed.starts_with("default_model") && {
            let rest = trimmed["default_model".len()..].trim_start();
            rest.starts_with('=')
        } {
            out.push_str(&line);
            out.push('\n');
            done = true;
            continue;
        }
        out.push_str(text);
    }
    if done {
        out
    } else {
        format!("{line}\n{}{out}", if out.is_empty() { "" } else { "\n" })
    }
}

/// Set `keys` (name, TOML value) in the table `[table]`, keeping the rest of
/// the file as it is: a key already in the table is replaced in place, a
/// missing one goes at the end of the table, and a missing table is added at
/// the end of the file. A sub-table (`[table.more]`) ends the table, since
/// plain keys have to come before it.
pub fn set_table_keys(source: &str, table: &str, keys: &[(&str, String)]) -> String {
    let header = format!("[{table}]");
    let is_key = |line: &str, key: &str| {
        line.trim_start()
            .strip_prefix(key)
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    };
    let mut lines: Vec<String> = source.split_inclusive('\n').map(str::to_owned).collect();
    if let Some(line) = lines.last_mut()
        && !line.ends_with('\n')
    {
        line.push('\n');
    }
    let start = lines.iter().position(|line| line.trim() == header);
    let Some(start) = start else {
        let mut out = lines.concat();
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&header);
        out.push('\n');
        for (key, value) in keys {
            out.push_str(&format!("{key} = {value}\n"));
        }
        return out;
    };
    let end = lines[start + 1..]
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .map_or(lines.len(), |offset| start + 1 + offset);
    let mut missing = Vec::new();
    for (key, value) in keys {
        match (start + 1..end).find(|&index| is_key(&lines[index], key)) {
            Some(index) => lines[index] = format!("{key} = {value}\n"),
            None => missing.push(format!("{key} = {value}\n")),
        }
    }
    // New keys go after the table's last key, before any blank lines or
    // comments that lead into the next table.
    let mut at = end;
    while at > start + 1 {
        let line = lines[at - 1].trim();
        if line.is_empty() || line.starts_with('#') {
            at -= 1;
        } else {
            break;
        }
    }
    lines.splice(at..at, missing);
    lines.concat()
}

/// Write `text` over the file at `config_path` once it is known to load,
/// keeping the file's permissions.
pub fn replace_checked(config_path: &Path, text: &str) -> Result<()> {
    let directory = config_path
        .parent()
        .context("the configuration path has no directory")?;
    ensure_directory(directory, 0o700)?;
    let check = directory.join(format!(".config.check-{}.toml", std::process::id()));
    write_private(&check, text.as_bytes(), 0o600)?;
    let checked = XshellConfig::load(Some(&check));
    let _ = std::fs::remove_file(&check);
    if let Err(error) = checked {
        bail!("the configuration would not load: {error:#}");
    }
    let mode = std::fs::metadata(config_path)
        .map(|metadata| metadata.permissions().mode() & 0o777)
        .unwrap_or(0o600);
    write_private(config_path, text.as_bytes(), mode)
}

/// Record the setup's answers: the approval policy and high security mode
/// under `[agent]`, and the session service under `[session_fabric]`.
pub fn save_setup(config_path: &Path, auto: bool, high: bool, sessions: bool) -> Result<()> {
    let source = std::fs::read_to_string(config_path).unwrap_or_default();
    let approval = if auto && !high { "auto" } else { "ask" };
    let text = set_table_keys(
        &source,
        "agent",
        &[
            ("approval", quote(approval)),
            ("high_security", high.to_string()),
            ("guide", "true".into()),
        ],
    );
    // The session host runs agent commands for every client, so it may run
    // them unattended only when this person chose auto mode, and never in
    // high security mode. Not required: without the daemon, xshell carries
    // on locally rather than refusing to start.
    let text = set_table_keys(
        &text,
        "session_fabric",
        &[
            ("enabled", sessions.to_string()),
            ("required", "false".into()),
            ("max_approval", quote(approval)),
        ],
    );
    replace_checked(config_path, &text)
}

/// Make the saved profile `name` the default in the file at `config_path`,
/// keeping the rest of the file as it is.
pub fn make_default(config_path: &Path, name: &str) -> Result<()> {
    let source = std::fs::read_to_string(config_path)
        .with_context(|| format!("cannot read {}", config_path.display()))?;
    let text = set_default(&source, name);
    let directory = config_path
        .parent()
        .context("the configuration path has no directory")?;
    let check = directory.join(format!(".config.check-{}.toml", std::process::id()));
    write_private(&check, text.as_bytes(), 0o600)?;
    let checked = XshellConfig::load(Some(&check));
    let _ = std::fs::remove_file(&check);
    if let Err(error) = checked {
        bail!("the configuration would not load: {error:#}");
    }
    let mode = std::fs::metadata(config_path)
        .map(|metadata| metadata.permissions().mode() & 0o777)
        .unwrap_or(0o600);
    write_private(config_path, text.as_bytes(), mode)
}

/// The profile table to append.
pub fn table(
    name: &str,
    server: &Discovery,
    model: &str,
    key_file: Option<&Path>,
    settings: &Settings,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n# Added by the xshell welcome screen: {} at {}.",
        server.kind.label(),
        server.root
    );
    let bare = name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    let key = if bare { name.to_owned() } else { quote(name) };
    let _ = writeln!(out, "[models.{key}]");
    let _ = writeln!(out, "provider = {}", quote(server.kind.provider()));
    let _ = writeln!(out, "model = {}", quote(model));
    let _ = writeln!(out, "base_url = {}", quote(&server.base_url()));
    if let Some(path) = key_file {
        let _ = writeln!(out, "# The key is in its own file, readable only by you.");
        let _ = writeln!(
            out,
            "api_key_command = [\"/bin/cat\", {}]",
            quote(&path.display().to_string())
        );
    }
    for line in &settings.lines {
        let _ = writeln!(out, "{line}");
    }
    out
}

fn write_private(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let directory = path.parent().context("the path has no directory")?;
    let temporary = directory.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file"),
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&temporary)
        .with_context(|| format!("cannot write {}", temporary.display()))?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)
        .with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

fn ensure_directory(path: &Path, mode: u32) -> Result<()> {
    if !path.exists() {
        std::fs::create_dir_all(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Save `model` on `server` as a profile in the file at `config_path`,
/// with `key` in its own file: the default one when `default` says so or
/// the file names no other.
pub fn save(
    config_path: &Path,
    server: &Discovery,
    model: &str,
    key: Option<&str>,
    settings: &Settings,
    default: bool,
) -> Result<Saved> {
    let source = if config_path.exists() {
        std::fs::read_to_string(config_path)
            .with_context(|| format!("cannot read {}", config_path.display()))?
    } else {
        String::new()
    };
    let existing = if config_path.exists() {
        XshellConfig::load(Some(config_path))
            .map(|(config, _)| config)
            .context("fix the configuration file first")?
    } else {
        XshellConfig::default()
    };
    let directory = config_path
        .parent()
        .context("the configuration path has no directory")?;
    ensure_directory(directory, 0o700)?;
    let key = key
        .map(str::trim)
        .filter(|key| !key.is_empty() && server.kind.takes_key());
    let same = existing.models.iter().find(|(_, profile)| {
        profile.provider.as_str() == server.kind.provider()
            && profile.model == model
            && profile.base_url.as_deref() == Some(server.base_url().as_str())
    });
    let (name, mut text) = match same {
        // Already a profile: renew its key file.
        Some((name, profile)) if key.is_none() || profile.api_key_command.is_some() => {
            (name.clone(), source.clone())
        }
        _ => {
            let taken: Vec<String> = existing.models.keys().cloned().collect();
            let name = unique(&base_name(server), &taken);
            let key_file = key.map(|_| directory.join("keys").join(format!("{name}.key")));
            let mut text = source.clone();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            let table = table(&name, server, model, key_file.as_deref(), settings);
            text.push_str(if text.is_empty() {
                table.trim_start()
            } else {
                &table
            });
            (name, text)
        }
    };
    if default || existing.default_model.is_none() {
        text = set_default(&text, &name);
    }
    if let Some(key) = key {
        let keys = directory.join("keys");
        ensure_directory(&keys, 0o700)?;
        let key_file = keys.join(format!("{name}.key"));
        let uses_file = text.contains(&key_file.display().to_string());
        if uses_file {
            write_private(&key_file, key.as_bytes(), 0o600)?;
        }
    }
    // Check the result as xshell will read it before replacing anything.
    let check = directory.join(format!(".config.check-{}.toml", std::process::id()));
    write_private(&check, text.as_bytes(), 0o600)?;
    let checked = XshellConfig::load(Some(&check));
    let _ = std::fs::remove_file(&check);
    if let Err(error) = checked {
        bail!("the new configuration would not load: {error:#}");
    }
    let mode = std::fs::metadata(config_path)
        .map(|metadata| metadata.permissions().mode() & 0o777)
        .unwrap_or(0o600);
    write_private(config_path, text.as_bytes(), mode)?;
    Ok(Saved {
        name,
        path: config_path.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::probe::Reported;
    use super::*;
    use std::time::Duration;

    #[test]
    fn table_keys_are_replaced_in_place_or_added() {
        let source = "default_model = \"a\"\n\n[session_fabric]\nenabled = false\n# a note\nmax_approval = \"ask\"\n\n# Sub-tables go after.\n[session_fabric.compaction]\nmax_history_bytes = 1\n";
        let text = set_table_keys(
            source,
            "session_fabric",
            &[("enabled", "true".into()), ("required", "false".into())],
        );
        assert!(text.contains("[session_fabric]\nenabled = true\n# a note\nmax_approval = \"ask\"\nrequired = false\n\n# Sub-tables go after.\n[session_fabric.compaction]"), "{text}");
        let text = set_table_keys(&text, "agent", &[("approval", "\"auto\"".into())]);
        assert!(
            text.ends_with("max_history_bytes = 1\n\n[agent]\napproval = \"auto\"\n"),
            "{text}"
        );
        // A commented-out key is not the key.
        let text = set_table_keys(
            "[agent]\n# approval = \"off\"\n",
            "agent",
            &[("approval", "\"ask\"".into())],
        );
        assert_eq!(text, "[agent]\napproval = \"ask\"\n# approval = \"off\"\n");
    }

    #[test]
    fn the_setup_saves_a_loadable_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, "default_model = \"m\"\n\n[models.m]\nprovider = \"ollama\"\nmodel = \"x\"\nbase_url = \"http://h:11434\"\n").unwrap();
        save_setup(&path, true, false, true).unwrap();
        let (config, _) = XshellConfig::load(Some(&path)).unwrap();
        assert_eq!(
            config.agent.approval,
            Some(xshell_execution::ApprovalPolicy::Auto)
        );
        assert!(!config.agent.high_security);
        assert!(config.agent.guide);
        assert!(config.session_fabric.enabled);
        // High security records ask, for the client and the session host.
        save_setup(&path, true, true, false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("approval = \"ask\"") && text.contains("max_approval = \"ask\""),
            "{text}"
        );
        let (config, _) = XshellConfig::load(Some(&path)).unwrap();
        assert!(config.agent.high_security && !config.session_fabric.enabled);
    }

    fn server(kind: ServerKind, root: &str) -> Discovery {
        Discovery {
            kind,
            root: root.into(),
            models: vec!["qwen3:8b".into()],
            latency: Duration::ZERO,
        }
    }

    fn info() -> ModelInfo {
        ModelInfo {
            max_context: Some(Reported {
                value: 131072,
                source: "Ollama /api/show model_info",
            }),
            vision: Some(Reported {
                value: false,
                source: "Ollama /api/show capabilities",
            }),
            ..ModelInfo::default()
        }
    }

    #[test]
    fn default_model_is_replaced_or_added() {
        assert_eq!(set_default("", "a"), "default_model = \"a\"\n");
        assert_eq!(
            set_default("# c\ndefault_model = \"old\"\n[models.x]\n", "new"),
            "# c\ndefault_model = \"new\"\n[models.x]\n"
        );
        assert_eq!(
            set_default("[rendering]\ndefault_model = 1\n", "n"),
            "default_model = \"n\"\n\n[rendering]\ndefault_model = 1\n"
        );
    }

    #[test]
    fn names_come_from_the_machine() {
        assert_eq!(
            base_name(&server(ServerKind::Ollama, "http://gpu-box:11434")),
            "gpu-box"
        );
        assert_eq!(
            base_name(&server(ServerKind::Ollama, "http://127.0.0.1:11434")),
            "ollama"
        );
        assert_eq!(
            base_name(&server(ServerKind::LmStudio, "http://10.0.0.7:1234")),
            "lmstudio-7"
        );
        assert_eq!(
            base_name(&server(
                ServerKind::OpenRouter,
                "https://openrouter.ai/api/v1"
            )),
            "openrouter"
        );
        assert_eq!(unique("a", &["a".into(), "a-2".into()]), "a-3");
    }

    #[test]
    fn an_ollama_profile_gets_a_window_it_sends() {
        let settings = settings(ServerKind::Ollama, &info());
        assert_eq!(settings.context_tokens, Some(32768));
        let text = settings.lines.join("\n");
        assert!(text.contains("context_tokens = 32768"));
        assert!(text.contains("reserve_output_tokens = 4096"));
        assert!(!text.contains("max_output_tokens"));
    }

    #[test]
    fn a_model_that_can_think_is_set_to_think_hard() {
        let thinking = |value| ModelInfo {
            thinking: Some(Reported {
                value,
                source: "Ollama /api/show capabilities",
            }),
            ..info()
        };
        let text = settings(ServerKind::Ollama, &thinking(true))
            .lines
            .join("\n");
        assert!(text.contains("think = \"high\""), "{text}");
        for unthinking in [thinking(false), info()] {
            let text = settings(ServerKind::Ollama, &unthinking).lines.join("\n");
            assert!(!text.contains("think"), "{text}");
        }
        // The level sets the effort too, so none is written beside it.
        let router = ModelInfo {
            effort: Some(Reported {
                value: true,
                source: "OpenRouter /models",
            }),
            ..thinking(true)
        };
        let text = settings(ServerKind::OpenRouter, &router).lines.join("\n");
        assert!(
            text.contains("think = \"high\"") && !text.contains("effort ="),
            "{text}"
        );
        let effort_only = ModelInfo {
            thinking: None,
            ..router
        };
        let text = settings(ServerKind::OpenRouter, &effort_only)
            .lines
            .join("\n");
        assert!(
            text.contains("effort = \"medium\"") && !text.contains("think"),
            "{text}"
        );
        // What is written loads.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        save(
            &path,
            &server(ServerKind::Ollama, "http://gpu-box:11434"),
            "qwen3:8b",
            None,
            &settings(ServerKind::Ollama, &thinking(true)),
            true,
        )
        .unwrap();
        let (config, _) = XshellConfig::load(Some(&path)).unwrap();
        assert_eq!(
            config.models["gpu-box"].think,
            Some(xshell_core::ThinkLevel::High)
        );
    }

    #[test]
    fn a_saved_profile_loads_and_is_the_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("xshell").join("config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# mine\n[rendering]\ncolor = \"auto\"\n").unwrap();
        let ollama = server(ServerKind::Ollama, "http://gpu-box:11434");
        let saved = save(
            &path,
            &ollama,
            "qwen3:8b",
            None,
            &settings(ServerKind::Ollama, &info()),
            true,
        )
        .unwrap();
        assert_eq!(saved.name, "gpu-box");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("default_model = \"gpu-box\"\n") && text.contains("# mine"));
        let (config, _) = XshellConfig::load(Some(&path)).unwrap();
        let profile = &config.models["gpu-box"];
        assert_eq!(profile.context_tokens, Some(32768));
        assert_eq!(profile.base_url.as_deref(), Some("http://gpu-box:11434"));
        // The same model again changes nothing but the default.
        let again = save(&path, &ollama, "qwen3:8b", None, &Settings::default(), true).unwrap();
        assert_eq!(again.name, "gpu-box");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        let router = server(ServerKind::OpenRouter, "https://openrouter.ai/api/v1");
        save(
            &path,
            &router,
            "x/y",
            Some("sk-secret"),
            &Settings::default(),
            false,
        )
        .unwrap();
        // Added next to a default one, which stays.
        let (config, _) = XshellConfig::load(Some(&path)).unwrap();
        assert_eq!(config.default_model.as_deref(), Some("gpu-box"));
        let saved = save(
            &path,
            &router,
            "x/y",
            Some("sk-secret"),
            &Settings::default(),
            true,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-secret"));
        let key_file = path.parent().unwrap().join("keys/openrouter.key");
        assert_eq!(std::fs::read_to_string(&key_file).unwrap(), "sk-secret");
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let (config, _) = XshellConfig::load(Some(&path)).unwrap();
        assert_eq!(config.default_model.as_deref(), Some(saved.name.as_str()));
        assert!(config.models["openrouter"].api_key_command.is_some());
    }
}
