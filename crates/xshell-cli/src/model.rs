//! Model profiles: `//model`, adapter construction, and profile display.

use crate::audit::AuditRuntime;
use crate::config::{ActiveModel, Provider, XshellConfig};
use anyhow::{Result, bail};
use std::env;
use std::path::Path;
use xshell_adapters::AgentAdapter;
use xshell_audit::AuditEvent;
use xshell_core::{ChatMessage, ControlCommand, InputRoute, ThinkLevel};
use xshell_execution::{AdapterConfig, build_adapter as build_execution_adapter};

/// What `//think` takes to go back to the level the profile sets.
pub(crate) const DEFAULT_THINK: &str = "default";

pub(crate) fn build_adapter(
    active: &ActiveModel,
    include_credentials: bool,
) -> Result<Box<dyn AgentAdapter>> {
    if include_credentials && active.api_key_command && active.credential_command.is_none() {
        bail!(
            "this model's credential comes from a command configured on its session host, so \
it can only be used through that host"
        );
    }
    build_execution_adapter(&AdapterConfig {
        provider: active.provider.as_str().into(),
        model: active.model.clone(),
        base_url: active.base_url.clone(),
        api_key_env: include_credentials
            .then(|| active.api_key_env.clone())
            .flatten(),
        api_key_command: include_credentials
            .then(|| active.credential_command.clone())
            .flatten(),
        vision: active.vision,
        max_images: active.max_images,
        context_tokens: active.context_tokens,
        anthropic: active.anthropic.clone(),
        openai: active.openai.clone(),
        think: active.think,
    })
}

/// `//think`: show how hard the model thinks, or `//think LEVEL`: change it
/// for this session from the next turn; `//think default` goes back to what
/// the profile sets, if anything. The adapter is rebuilt; in a daemon
/// session the next turn sends the session's binding with the new level.
pub(crate) fn handle_think_command(
    args: Vec<String>,
    config: &XshellConfig,
    active: &mut ActiveModel,
    agent: &mut Box<dyn AgentAdapter>,
    daemon_owned: bool,
) -> Result<()> {
    let level = match args.as_slice() {
        [] => {
            print_think(active);
            return Ok(());
        }
        [level] if level == DEFAULT_THINK => {
            return default_think(config, active, agent, daemon_owned);
        }
        [level] => ThinkLevel::parse(level).map_err(anyhow::Error::msg)?,
        _ => bail!("usage: //think [default|off|low|medium|high|xhigh]"),
    };
    let mut next = active.clone();
    next.think = Some(level);
    // The level chooses from now on: a profile's own effort would otherwise
    // win over it. Anthropic's effort also shapes a reply without
    // thinking, so turning thinking off keeps it there.
    let mut dropped = next.openai.effort.take();
    if level.is_on() {
        dropped = dropped.or(next.anthropic.effort.take());
    }
    *agent = build_adapter(&next, !daemon_owned)?;
    *active = next;
    if let Some(effort) = dropped {
        println!("the profile's effort = {effort:?} no longer applies in this session");
    }
    print_next_think(level.as_str(), active, daemon_owned);
    Ok(())
}

/// `//think default`: the level and the effort are the profile's again.
fn default_think(
    config: &XshellConfig,
    active: &mut ActiveModel,
    agent: &mut Box<dyn AgentAdapter>,
    daemon_owned: bool,
) -> Result<()> {
    let mut next = active.clone();
    next.think = None;
    if let Some(name) = active.profile_name.as_deref()
        && let Ok(profile) = config.resolve_profile(name)
    {
        next.think = profile.think;
        next.openai.effort = profile.openai.effort;
        next.anthropic.effort = profile.anthropic.effort;
    }
    *agent = build_adapter(&next, !daemon_owned)?;
    *active = next;
    let says = match think_word(active) {
        Some(word) => format!("{DEFAULT_THINK} ({word}, set in the profile)"),
        None => match crate::choices::server_default(active) {
            Some(level) => format!("{DEFAULT_THINK} ({level}, the server's default)"),
            None => format!("{DEFAULT_THINK} (the model decides)"),
        },
    };
    print_next_think(&says, active, daemon_owned);
    Ok(())
}

fn print_next_think(says: &str, active: &ActiveModel, daemon_owned: bool) {
    println!(
        "think: {says} from the next turn{}",
        if daemon_owned {
            " (the session host uses it too)"
        } else {
            ""
        }
    );
    println!("sent as: {}", think_wire(active));
}

/// How hard `active` is set to think, in a word: a level, or an effort of
/// the profile's own. `None` where nothing is sent and the model decides.
pub(crate) fn think_word(active: &ActiveModel) -> Option<String> {
    let effort = match active.provider {
        Provider::Openai => active.openai.effort.clone(),
        Provider::Anthropic => active.anthropic.effort.clone(),
        Provider::Ollama => None,
    };
    match active.think {
        Some(ThinkLevel::Off) => Some(ThinkLevel::Off.to_string()),
        Some(level) => Some(effort.unwrap_or_else(|| level.to_string())),
        // Anthropic thinks only when asked to, whatever the effort.
        None if active.provider == Provider::Anthropic
            && active.anthropic.thinking.as_deref() != Some("adaptive") =>
        {
            Some(ThinkLevel::Off.to_string())
        }
        None => effort,
    }
}

fn print_think(active: &ActiveModel) {
    match active.think {
        Some(level) => println!("think: {level}"),
        None => match crate::choices::server_default(active) {
            Some(level) => println!("think: not set (the server's default, {level})"),
            None => println!("think: not set (the model's default)"),
        },
    }
    println!("sent as: {}", think_wire(active));
    println!(
        "levels: default, off, low, medium, high, xhigh; //think LEVEL changes it for this session"
    );
}

/// What the active model's think level is sent as, for its provider.
pub(crate) fn think_wire(active: &ActiveModel) -> String {
    let think = active.think;
    let explicit = match active.provider {
        Provider::Openai => active.openai.effort.as_deref(),
        Provider::Anthropic => active.anthropic.effort.as_deref(),
        Provider::Ollama => None,
    };
    let effort = explicit.or_else(|| think.and_then(ThinkLevel::effort));
    let effort_note = |field: &str| match effort {
        Some(effort) if explicit.is_some() => {
            format!("{field} = {effort:?} (the profile's effort)")
        }
        Some(effort) => format!("{field} = {effort:?}"),
        None => format!("no {field}"),
    };
    match (active.provider, think) {
        (Provider::Ollama, None) => "nothing (Ollama's default for the model)".into(),
        (Provider::Ollama, Some(level)) => format!("think: {}", level.is_on()),
        (Provider::Openai, None) if explicit.is_none() => "nothing".into(),
        (Provider::Openai, _) if active.openai.uses_responses() => effort_note("reasoning.effort"),
        (Provider::Openai, _) if xshell_adapters::is_openai_host(&active.base_url) => {
            effort_note("reasoning_effort")
        }
        (Provider::Openai, None) => effort_note("reasoning_effort"),
        (Provider::Openai, Some(level)) => format!(
            "chat_template_kwargs.enable_thinking = {}, {}",
            level.is_on(),
            effort_note("reasoning_effort")
        ),
        (Provider::Anthropic, None) => match active.anthropic.thinking.as_deref() {
            Some("adaptive") => format!(
                "adaptive thinking (the profile's), {}",
                effort_note("output_config.effort")
            ),
            _ => format!("no thinking, {}", effort_note("output_config.effort")),
        },
        (Provider::Anthropic, Some(ThinkLevel::Off)) => format!(
            "no thinking (thinking omitted), {}",
            effort_note("output_config.effort")
        ),
        (Provider::Anthropic, Some(_)) => {
            format!("adaptive thinking, {}", effort_note("output_config.effort"))
        }
    }
}

/// `//model add`: the form that adds a profile to the configuration, and
/// the command that switches to it. `None` when the person left the form,
/// or when the running session host cannot use the new profile yet.
pub(crate) fn add_model(
    config_path: &Path,
    config: &mut XshellConfig,
    daemon_owned: bool,
) -> Result<Option<InputRoute>> {
    let Some(name) = crate::chat::step_aside(|| crate::splash::add_model(config_path))? else {
        return Ok(None);
    };
    config.reload_models(config_path)?;
    crate::choices::set_profiles(config);
    // The session host takes the commands that give it keys from the
    // configuration when it starts, and only then.
    let has_key = config
        .models
        .get(&name)
        .is_some_and(|profile| profile.api_key_command.is_some());
    if daemon_owned && has_key {
        println!("model profile {name:?} added");
        println!(
            "the session host reads its key when it starts: run `xshelld service restart` \
(it ends turns under way), then //model {name}"
        );
        return Ok(None);
    }
    Ok(Some(InputRoute::Control(ControlCommand::Model(vec![
        "use".into(),
        name,
    ]))))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_model_command(
    args: Vec<String>,
    config: &XshellConfig,
    active: &mut ActiveModel,
    agent: &mut Box<dyn AgentAdapter>,
    history: &mut Vec<ChatMessage>,
    system_prompt: &str,
    audit: &mut AuditRuntime,
    daemon_owned: bool,
) -> Result<()> {
    // The chat screen opens the list to choose from instead (choices.rs).
    if args.is_empty() || args == ["list"] {
        print_model_profiles(config, active);
        return Ok(());
    }
    if args == ["show"] {
        print_model(active, daemon_owned);
        return Ok(());
    }
    if args == ["add"] {
        bail!("//model add needs the chat screen; xshell setup adds a model too");
    }

    let name = match args.as_slice() {
        [name] => name,
        [command, name] if command == "use" => name,
        _ => bail!("usage: //model [show|list|add|PROFILE] or //model use PROFILE"),
    };
    switch_model_profile(
        name,
        config,
        active,
        agent,
        history,
        system_prompt,
        audit,
        daemon_owned,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn switch_model_profile(
    name: &str,
    config: &XshellConfig,
    active: &mut ActiveModel,
    agent: &mut Box<dyn AgentAdapter>,
    history: &mut Vec<ChatMessage>,
    system_prompt: &str,
    audit: &mut AuditRuntime,
    daemon_owned: bool,
) -> Result<()> {
    let next = config.resolve_profile(name)?;
    // Compared as bindings: where the active one came from does not matter.
    if next.to_session_binding() == active.to_session_binding() {
        println!("model profile {name:?} is already active");
        return Ok(());
    }

    let next_agent = build_adapter(&next, !daemon_owned)?;
    audit.append(AuditEvent::ModelSwitched {
        profile: name.into(),
        model: next.model.clone(),
    })?;
    *agent = next_agent;
    *active = next;
    history.clear();
    history.push(ChatMessage::system(system_prompt));
    println!("switched to model profile {name:?}; conversation history was cleared");
    print_model(active, daemon_owned);
    Ok(())
}

pub(crate) fn print_model_profiles(config: &XshellConfig, active: &ActiveModel) {
    if config.models.is_empty() {
        println!("no named model profiles are configured");
        return;
    }
    for (name, profile) in &config.models {
        let marker = if active.profile_name.as_deref() == Some(name) {
            "*"
        } else {
            " "
        };
        println!(
            "{marker} {name} — {:?} / {}",
            profile.provider, profile.model
        );
    }
}

pub(crate) fn print_model(active: &ActiveModel, daemon_owned: bool) {
    println!(
        "profile: {}",
        active.profile_name.as_deref().unwrap_or("(command-line)")
    );
    println!("provider: {:?}", active.provider);
    println!("model: {}", active.model);
    println!("endpoint: {}", active.base_url);
    if active.provider == Provider::Openai {
        println!(
            "api: {}",
            if active.openai.uses_responses() {
                "responses"
            } else {
                "chat completions"
            }
        );
        if let Some(effort) = &active.openai.effort {
            println!("reasoning effort: {effort}");
        }
    }
    if let Some(level) = active.think {
        println!("think: {level} ({})", think_wire(active));
    }
    match active.max_history_bytes {
        Some(0) => println!("history budget: unlimited (profile)"),
        Some(bytes) => println!("history budget: {bytes} bytes (profile)"),
        None => println!("history budget: session default"),
    }
    if let Some(tokens) = active.context_tokens {
        match active.reserve_output_tokens {
            Some(reserve) => {
                println!("context window: {tokens} tokens ({reserve} held back for replies)")
            }
            None => println!("context window: {tokens} tokens"),
        }
    }
    if active.provider != Provider::Ollama {
        if daemon_owned {
            println!("credentials: resolved by xshelld");
            return;
        }
        let credential_status = match active.api_key_env.as_deref() {
            Some(variable) if env::var_os(variable).is_some() => "set",
            Some(_) => "missing",
            None if active.api_key_command => "from the profile's command",
            None => "not configured",
        };
        println!("credentials: {credential_status}");
    }
}

pub(crate) fn active_model_label(active: &ActiveModel) -> &str {
    active.profile_name.as_deref().unwrap_or(&active.model)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(provider: Provider, base_url: &str) -> ActiveModel {
        ActiveModel {
            profile_name: Some("p".into()),
            provider,
            model: "m".into(),
            base_url: base_url.into(),
            api_key_env: None,
            api_key_command: false,
            credential_command: None,
            max_history_bytes: None,
            context_tokens: None,
            reserve_output_tokens: None,
            vision: false,
            max_images: None,
            anthropic: Default::default(),
            openai: Default::default(),
            think: None,
            origin_host_id: None,
        }
    }

    #[test]
    fn think_sets_the_level_and_drops_a_profile_effort() {
        let mut model = active(Provider::Openai, "http://127.0.0.1:8000/v1");
        model.openai.effort = Some("low".into());
        let mut agent = build_adapter(&model, false).unwrap();
        let config = XshellConfig::default();
        handle_think_command(vec!["high".into()], &config, &mut model, &mut agent, false).unwrap();
        assert_eq!(model.think, Some(ThinkLevel::High));
        assert_eq!(model.openai.effort, None);
        assert_eq!(
            think_wire(&model),
            "chat_template_kwargs.enable_thinking = true, reasoning_effort = \"high\""
        );
        handle_think_command(vec!["off".into()], &config, &mut model, &mut agent, false).unwrap();
        assert_eq!(
            think_wire(&model),
            "chat_template_kwargs.enable_thinking = false, no reasoning_effort"
        );
        let error =
            handle_think_command(vec!["max".into()], &config, &mut model, &mut agent, false)
                .unwrap_err()
                .to_string();
        assert!(error.contains("off, low, medium, high, xhigh"), "{error}");
        assert_eq!(model.think, Some(ThinkLevel::Off));
    }

    #[test]
    fn think_default_goes_back_to_what_the_profile_sets() {
        let config: XshellConfig = xshell_session::parse_config_toml(
            r#"
            [models.level]
            provider = "openai"
            model = "m"
            think = "high"
            [models.effort]
            provider = "openai"
            model = "m"
            effort = "max"
            [models.plain]
            provider = "ollama"
            model = "m"
            [models.claude]
            provider = "anthropic"
            model = "m"
            effort = "low"
            "#,
        )
        .unwrap();
        for (name, word) in [
            ("level", Some("high")),
            ("effort", Some("max")),
            ("plain", None),
            ("claude", Some("off")),
        ] {
            let profile = config.resolve_profile(name).unwrap();
            assert_eq!(think_word(&profile).as_deref(), word, "{name}");
            let mut model = profile.clone();
            let mut agent = build_adapter(&model, false).unwrap();
            for level in ["medium", "default"] {
                let args = vec![level.into()];
                handle_think_command(args, &config, &mut model, &mut agent, true).unwrap();
                if level == "medium" {
                    assert_eq!(think_word(&model).as_deref(), Some("medium"), "{name}");
                }
            }
            assert_eq!(model, profile, "{name}");
        }
    }

    #[test]
    fn think_is_described_for_each_provider() {
        let mut ollama = active(Provider::Ollama, "http://127.0.0.1:11434");
        assert!(think_wire(&ollama).starts_with("nothing"));
        ollama.think = Some(ThinkLevel::Off);
        assert_eq!(think_wire(&ollama), "think: false");
        let mut openai = active(Provider::Openai, "https://api.openai.com/v1");
        openai.think = Some(ThinkLevel::Medium);
        assert_eq!(think_wire(&openai), "reasoning_effort = \"medium\"");
        openai.openai.api = Some("responses".into());
        assert_eq!(think_wire(&openai), "reasoning.effort = \"medium\"");
        let mut claude = active(Provider::Anthropic, "https://api.anthropic.com");
        claude.think = Some(ThinkLevel::Xhigh);
        assert_eq!(
            think_wire(&claude),
            "adaptive thinking, output_config.effort = \"xhigh\""
        );
    }
}
