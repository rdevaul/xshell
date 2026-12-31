use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xshell_adapters::AnthropicOptions;
use xshell_audit::AuditConfig;
use xshell_core::{AnthropicSettings, OpenAiSettings, ThinkLevel};
use xshell_execution::ApprovalPolicy;
use xshell_execution::{
    CommandCredential, CredentialCommandSpec, LimitSettings, Policy, PolicyConfig, TurnLimits,
};
use xshell_release::ReleaseSource;
use xshell_session::{ModelBinding, SessionConfig};
pub use xshell_view::{OutputMode, RenderingConfig};

use crate::view::ViewConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Ollama,
    Openai,
    Anthropic,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Ollama => "ollama",
            Provider::Openai => "openai",
            Provider::Anthropic => "anthropic",
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelProfile {
    pub provider: Provider,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    /// A command whose standard output is the credential, instead of
    /// `api_key_env`: a program and its arguments, run without a shell. For
    /// gateways that issue short-lived tokens.
    #[serde(default)]
    pub api_key_command: Option<Vec<String>>,
    /// Environment variables the credential command receives, besides the
    /// few every agent command gets (PATH, HOME and the like).
    #[serde(default)]
    pub api_key_command_env: Vec<String>,
    /// How long a credential from the command is used before the command
    /// runs again, such as "5m" (the default).
    #[serde(default)]
    pub api_key_ttl: Option<String>,
    /// History budget for this model, overriding `session_fabric.compaction`.
    /// Size it to the model's context window; 0 disables compaction.
    #[serde(default)]
    pub max_history_bytes: Option<usize>,
    /// The model's context window in tokens. When set, the enforced history
    /// budget is additionally capped by what this window can hold, so a
    /// `max_history_bytes` that is too large for the model cannot overflow it.
    #[serde(default)]
    pub context_tokens: Option<usize>,
    /// Tokens held back for the model's own reply when `context_tokens` is
    /// set. Defaults to `DEFAULT_RESERVE_OUTPUT_TOKENS`.
    #[serde(default)]
    pub reserve_output_tokens: Option<usize>,
    /// Limit profile for turns with this model, unless the command line or
    /// `//limits` chose one.
    #[serde(default)]
    pub limits: Option<String>,
    /// Whether the model takes images. Without it, images in the
    /// conversation are sent as short text placeholders.
    #[serde(default)]
    pub vision: bool,
    /// Send at most this many of the most recent images as images, for an
    /// endpoint that limits images per request; earlier ones become text
    /// placeholders naming them. Unset: no limit.
    #[serde(default)]
    pub max_images: Option<usize>,
    /// Anthropic only: the credential header, "x-api-key" or "bearer".
    #[serde(default)]
    pub auth: Option<String>,
    /// Anthropic only: the `anthropic-version` header.
    #[serde(default)]
    pub api_version: Option<String>,
    /// Anthropic: the effort level. Always set it: the default differs by
    /// model. OpenAI: how much the model reasons (`reasoning_effort`), sent
    /// only when set.
    #[serde(default)]
    pub effort: Option<String>,
    /// How hard the model thinks: "off", "low", "medium", "high" or
    /// "xhigh", mapped to each provider's own control (docs/thinking.md).
    /// `//think` changes it for a session. Unset: the model's default.
    #[serde(default)]
    pub think: Option<ThinkLevel>,
    /// OpenAI only: "chat" for Chat Completions (the default) or
    /// "responses" for the Responses API, which carries a reasoning model's
    /// reasoning from one tool step to the next.
    #[serde(default)]
    pub api: Option<String>,
    /// OpenAI with `api = "responses"` only: ask for a summary of the
    /// reasoning, "auto", "concise" or "detailed".
    #[serde(default)]
    pub reasoning_summary: Option<String>,
    /// Anthropic only: "adaptive" or "omit".
    #[serde(default)]
    pub thinking: Option<String>,
    /// Anthropic only: "omitted" or "summarized".
    #[serde(default)]
    pub thinking_display: Option<String>,
    /// Anthropic and OpenAI-compatible: the most tokens one reply may
    /// produce. Unset on an OpenAI-compatible profile: none is sent, and the
    /// server's default applies.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Anthropic only: extra `anthropic-beta` values.
    #[serde(default)]
    pub betas: Vec<String>,
    /// Anthropic only: whether to send `anthropic-beta` at all.
    #[serde(default)]
    pub send_betas: Option<bool>,
    /// Anthropic only: prompt-cache lifetime, "5m" (the default), "1h" or
    /// "off".
    #[serde(default)]
    pub cache_ttl: Option<String>,
    /// Anthropic only: "compact" for server-side compaction, or "none".
    #[serde(default)]
    pub context_management: Option<String>,
    /// Anthropic only: the prompt size in tokens that triggers compaction.
    #[serde(default)]
    pub compact_at_tokens: Option<u64>,
    /// Anthropic only: a summarization prompt to use instead of the API's.
    #[serde(default)]
    pub compact_instructions: Option<String>,
    /// Anthropic only: "append_only" (the default) keeps xshell from editing
    /// messages it has already sent; "editable" allows its own compaction.
    #[serde(default)]
    pub history: Option<String>,
}

impl ModelProfile {
    /// The profile's Anthropic settings, which are empty for other
    /// providers.
    pub fn anthropic_settings(&self) -> AnthropicSettings {
        AnthropicSettings {
            auth: self.auth.clone(),
            api_version: self.api_version.clone(),
            // On an OpenAI profile the effort is an OpenAI setting.
            effort: self
                .effort
                .clone()
                .filter(|_| self.provider != Provider::Openai),
            thinking: self.thinking.clone(),
            thinking_display: self.thinking_display.clone(),
            max_output_tokens: self.max_output_tokens,
            betas: self.betas.clone(),
            send_betas: self.send_betas,
            cache_ttl: self.cache_ttl.clone(),
            context_management: self.context_management.clone(),
            compact_at_tokens: self.compact_at_tokens,
            compact_instructions: self.compact_instructions.clone(),
            history: self.history.clone(),
        }
    }

    /// The profile's OpenAI settings, which are empty for other providers.
    pub fn openai_settings(&self) -> OpenAiSettings {
        OpenAiSettings {
            api: self.api.clone(),
            effort: self
                .effort
                .clone()
                .filter(|_| self.provider == Provider::Openai),
            reasoning_summary: self.reasoning_summary.clone(),
        }
    }

    /// The profile's credential command, if it has one.
    fn credential_command(&self, name: &str) -> Result<Option<CredentialCommandSpec>> {
        let command = xshell_session::credential_command_spec(
            name,
            self.api_key_env.as_deref(),
            self.api_key_command.as_deref(),
            &self.api_key_command_env,
            self.api_key_ttl.as_deref(),
        )?;
        if command.is_some() && self.provider == Provider::Ollama {
            bail!("provider = \"ollama\" sends no credential, so it takes no api_key_command");
        }
        Ok(command)
    }

    fn validate(&self, name: &str) -> Result<()> {
        self.credential_command(name)?;
        let settings = self.anthropic_settings();
        if self.provider == Provider::Openai {
            self.openai_settings()
                .validate()
                .map_err(anyhow::Error::msg)?;
        } else if self.api.is_some() || self.reasoning_summary.is_some() {
            bail!("api and reasoning_summary apply only to provider = \"openai\"");
        }
        if self.provider == Provider::Anthropic {
            if self.think.is_some() && self.thinking.is_some() {
                bail!("set either think or thinking, not both: think chooses the thinking");
            }
            AnthropicOptions::from_settings(&settings.with_think(self.think))
                .map_err(anyhow::Error::msg)?;
        } else {
            let mut others = settings;
            if self.provider == Provider::Openai {
                if others.max_output_tokens == Some(0) {
                    bail!("max_output_tokens must be positive");
                }
                others.max_output_tokens = None;
            }
            if !others.is_default() {
                bail!(
                    "auth, api_version, thinking, thinking_display, betas, send_betas, \
cache_ttl, context_management, compact_at_tokens, compact_instructions and history apply only to \
provider = \"anthropic\", and effort and max_output_tokens to \"anthropic\" and \"openai\""
                );
            }
        }
        Ok(())
    }
}

/// Turn limits: which profile applies when nothing else chooses one, and
/// the profiles themselves. `default` and `relaxed` are built in; a table
/// with either name overrides individual limits of the built-in, and a
/// table with another name defines a profile that starts from `default`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub limits: Option<String>,
    #[serde(default)]
    pub limit_profiles: BTreeMap<String, LimitSettings>,
    /// The approval policy when neither --approval nor XSHELL_APPROVAL
    /// chooses one. The welcome screen's setup writes it ("auto" for auto
    /// mode); unset means "ask".
    pub approval: Option<ApprovalPolicy>,
    /// High security mode: every agent command is put to a person, whatever
    /// `approval`, --approval or XSHELL_APPROVAL says, and no session host
    /// with this file runs one unattended.
    #[serde(default)]
    pub high_security: bool,
    /// Add xshell's own guide (skills/xshell/SKILL.md, built in) to the
    /// agent's instructions. The welcome screen's setup turns it on.
    #[serde(default)]
    pub guide: bool,
    /// Which model writes session recaps: "primary" (the session's own,
    /// the default), a profile name, or "off". Read by xshelld, which
    /// writes them (docs/recap.md).
    #[allow(dead_code)]
    pub recap: Option<String>,
    /// How long a session sits idle before its recap: "5m" by default.
    #[allow(dead_code)]
    pub recap_after: Option<String>,
    /// What a message sent while a turn runs does: "steer" (the default)
    /// hands it to the running turn when its model takes that, "queue"
    /// keeps it for the next turn (docs/steering.md).
    #[serde(default)]
    pub during_turn: DuringTurn,
}

/// What a message sent during a turn does (`[agent] during_turn`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuringTurn {
    /// Hand it to the running turn at its next step; queue it when the
    /// model does not take messages mid-turn.
    #[default]
    Steer,
    /// Send it as the next turn once the running one ends.
    Queue,
}

/// Text that marks a system prompt as carrying the guide.
pub const GUIDE_MARK: &str = "# Working inside xshell";

/// The built-in guide to xshell for the agent, without its front matter.
pub const GUIDE: &str = include_str!("../skills/xshell/SKILL.md");

/// `prompt` with the guide after it.
pub fn with_guide(prompt: &str) -> String {
    let body = GUIDE
        .strip_prefix("---")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map_or(GUIDE, |(_, body)| body);
    format!("{prompt}\n\n{}", body.trim())
}

impl AgentConfig {
    /// The approval policy for this process: the command line's, else the
    /// configured one, else "ask"; high security clamps anything more
    /// permissive than "ask" down to it, with a note saying so.
    pub fn approval(&self, chosen: Option<ApprovalPolicy>) -> (ApprovalPolicy, Option<String>) {
        let wanted = chosen.or(self.approval).unwrap_or_default();
        if self.high_security
            && matches!(wanted, ApprovalPolicy::Auto | ApprovalPolicy::AutoSensitive)
        {
            return (
                ApprovalPolicy::Ask,
                Some(
                    "high security mode is on ([agent] high_security), so every agent command \
                     asks first"
                        .into(),
                ),
            );
        }
        (wanted, None)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XshellConfig {
    pub default_model: Option<String>,
    #[serde(default)]
    pub rendering: RenderingConfig,
    #[serde(default)]
    pub(crate) view: ViewConfig,
    #[serde(default)]
    pub audit: AuditConfig,
    pub remote_bootstrap: Option<ReleaseSource>,
    #[serde(default)]
    pub session_fabric: SessionConfig,
    #[serde(default)]
    pub agent: AgentConfig,
    #[serde(default)]
    pub models: BTreeMap<String, ModelProfile>,
    /// One per profile with an `api_key_command`, made when the file is
    /// loaded, so a credential stays cached across `//model` switches.
    #[serde(skip)]
    credential_commands: BTreeMap<String, Arc<CommandCredential>>,
}

impl XshellConfig {
    /// Take the model profiles as the file at `path` has them now. The rest
    /// of the configuration stays as this xshell started with it.
    pub(crate) fn reload_models(&mut self, path: &Path) -> Result<()> {
        let (fresh, _) = Self::load(Some(path))?;
        self.models = fresh.models;
        for (name, command) in fresh.credential_commands {
            self.credential_commands.entry(name).or_insert(command);
        }
        Ok(())
    }
}

impl ActiveModel {
    pub fn to_session_binding(&self) -> ModelBinding {
        ModelBinding {
            profile_name: self.profile_name.clone(),
            provider: self.provider.as_str().into(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
            api_key_command: self.api_key_command,
            max_history_bytes: self.max_history_bytes,
            context_tokens: self.context_tokens,
            reserve_output_tokens: self.reserve_output_tokens,
            vision: self.vision,
            max_images: self.max_images,
            anthropic: self.anthropic.clone(),
            openai: self.openai.clone(),
            think: self.think,
            subagents: None,
        }
    }

    pub fn from_session_binding(binding: ModelBinding) -> Result<Self> {
        let provider = match binding.provider.as_str() {
            "ollama" => Provider::Ollama,
            "openai" => Provider::Openai,
            "anthropic" => Provider::Anthropic,
            value => bail!("session uses unsupported provider {value:?}"),
        };
        let api_key_env = binding
            .api_key_env
            .map(|value| validate_api_key_env(value, binding.profile_name.as_deref()))
            .transpose()?;
        Ok(Self {
            profile_name: binding.profile_name,
            provider,
            model: binding.model,
            base_url: binding.base_url,
            api_key_env,
            api_key_command: binding.api_key_command,
            // The command is the session host's; this client never has it.
            credential_command: None,
            max_history_bytes: binding.max_history_bytes,
            context_tokens: binding.context_tokens,
            reserve_output_tokens: binding.reserve_output_tokens,
            vision: binding.vision,
            max_images: binding.max_images,
            anthropic: binding.anthropic,
            openai: binding.openai,
            think: binding.think,
            origin_host_id: None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ModelOverrides {
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveModel {
    pub profile_name: Option<String>,
    pub provider: Provider,
    pub model: String,
    pub base_url: String,
    pub api_key_env: Option<String>,
    /// Whether the profile takes its credential from a command
    /// (`api_key_command`), run by whichever host runs the model's turns.
    pub api_key_command: bool,
    /// That command, when the profile is this client's own. `None` for a
    /// model a session host supplied: only that host has the command.
    pub credential_command: Option<Arc<CommandCredential>>,
    pub max_history_bytes: Option<usize>,
    pub context_tokens: Option<usize>,
    pub reserve_output_tokens: Option<usize>,
    pub vision: bool,
    /// See `ModelProfile::max_images`.
    pub max_images: Option<usize>,
    /// Settings for the Anthropic provider; empty for the others.
    pub anthropic: AnthropicSettings,
    /// Settings for the OpenAI provider; empty for the others.
    pub openai: OpenAiSettings,
    /// How hard the model thinks: the profile's `think`, or what `//think`
    /// chose for this session.
    pub think: Option<ThinkLevel>,
    /// The host whose session supplied this binding, or `None` when it came
    /// from this client's own configuration and command line. A binding a
    /// host supplied is that host's to use: it is never sent to another
    /// host, which could otherwise be made to send its credential, or its
    /// conversation, to an endpoint the first host chose.
    pub origin_host_id: Option<String>,
}

impl XshellConfig {
    pub fn load(explicit_path: Option<&Path>) -> Result<(Self, PathBuf)> {
        let path = match explicit_path {
            Some(path) => path.to_owned(),
            None => default_config_path()?,
        };
        if !path.exists() {
            if explicit_path.is_some() {
                bail!("configuration file {} does not exist", path.display());
            }
            return Ok((Self::default(), path));
        }
        let source = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read configuration file {}", path.display()))?;
        let mut config: Self = xshell_session::parse_config_toml(&source)
            .with_context(|| format!("invalid configuration file {}", path.display()))?;
        config
            .view
            .validate()
            .with_context(|| format!("invalid configuration file {}", path.display()))?;
        if let Some(source) = &config.remote_bootstrap {
            source
                .validate()
                .with_context(|| format!("invalid configuration file {}", path.display()))?;
        }
        config
            .validate_limits()
            .with_context(|| format!("invalid configuration file {}", path.display()))?;
        for (name, profile) in &config.models {
            profile.validate(name).with_context(|| {
                format!(
                    "invalid configuration file {}: model profile {name:?}",
                    path.display()
                )
            })?;
            if let Some(command) = profile.credential_command(name)? {
                config
                    .credential_commands
                    .insert(name.clone(), Arc::new(CommandCredential::new(command)));
            }
        }
        // Every configured provider credential is kept out of the shells
        // this process starts, whichever profile ends up active.
        for profile in config.models.values() {
            if let Some(variable) = &profile.api_key_env {
                xshell_execution::protect_credential_variable(variable);
            }
        }
        Ok((config, path))
    }

    pub fn resolve_startup(
        &self,
        requested_profile: Option<&str>,
        overrides: ModelOverrides,
    ) -> Result<ActiveModel> {
        let selected_name = requested_profile
            .map(str::to_owned)
            .or_else(|| self.default_model.clone());
        let selected = selected_name
            .as_deref()
            .map(|name| self.profile(name))
            .transpose()?;

        let provider = overrides
            .provider
            .or_else(|| selected.map(|profile| profile.provider))
            .unwrap_or(Provider::Ollama);
        let model = overrides
            .model
            .or_else(|| selected.map(|profile| profile.model.clone()))
            .unwrap_or_else(|| "qwen3:8b".into());
        let base_url = overrides
            .base_url
            .or_else(|| selected.and_then(|profile| profile.base_url.clone()))
            .unwrap_or_else(|| default_base_url(provider).into());
        let mut api_key_env = overrides
            .api_key_env
            .or_else(|| selected.and_then(|profile| profile.api_key_env.clone()))
            .map(|name| validate_api_key_env(name, selected_name.as_deref()))
            .transpose()?;
        if api_key_env.is_none() && selected.is_none() {
            api_key_env = match provider {
                Provider::Openai => Some("OPENAI_API_KEY".into()),
                Provider::Anthropic => Some("ANTHROPIC_API_KEY".into()),
                Provider::Ollama => None,
            };
        }
        // A credential variable named on the command line replaces the
        // profile's command.
        let credential_command = match (&api_key_env, selected_name.as_deref(), selected) {
            (None, Some(name), Some(profile)) => self.credential_command(name, profile)?,
            _ => None,
        };

        Ok(ActiveModel {
            profile_name: selected_name,
            provider,
            model,
            base_url,
            api_key_env,
            api_key_command: credential_command.is_some(),
            credential_command,
            max_history_bytes: selected.and_then(|profile| profile.max_history_bytes),
            context_tokens: selected.and_then(|profile| profile.context_tokens),
            reserve_output_tokens: selected.and_then(|profile| profile.reserve_output_tokens),
            vision: selected.is_some_and(|profile| profile.vision),
            max_images: selected.and_then(|profile| profile.max_images),
            anthropic: selected
                .filter(|profile| profile.provider == provider)
                .map(ModelProfile::anthropic_settings)
                .unwrap_or_default(),
            openai: selected
                .filter(|profile| profile.provider == provider)
                .map(ModelProfile::openai_settings)
                .unwrap_or_default(),
            think: selected.and_then(|profile| profile.think),
            origin_host_id: None,
        })
    }

    pub fn resolve_profile(&self, name: &str) -> Result<ActiveModel> {
        let profile = self.profile(name)?;
        let credential_command = self.credential_command(name, profile)?;
        Ok(ActiveModel {
            profile_name: Some(name.into()),
            provider: profile.provider,
            model: profile.model.clone(),
            base_url: profile
                .base_url
                .clone()
                .unwrap_or_else(|| default_base_url(profile.provider).into()),
            api_key_env: profile
                .api_key_env
                .clone()
                .map(|value| validate_api_key_env(value, Some(name)))
                .transpose()?,
            api_key_command: credential_command.is_some(),
            credential_command,
            max_history_bytes: profile.max_history_bytes,
            context_tokens: profile.context_tokens,
            reserve_output_tokens: profile.reserve_output_tokens,
            vision: profile.vision,
            max_images: profile.max_images,
            anthropic: profile.anthropic_settings(),
            openai: profile.openai_settings(),
            think: profile.think,
            origin_host_id: None,
        })
    }

    /// The model to bind a session on `host_id` to, starting from `model`.
    ///
    /// A model from this client's own configuration, or one `host_id`
    /// itself supplied, is used as it is. One another host supplied is
    /// replaced by this configuration's profile of the same name, or by
    /// `fallback` (the model this client started with) when there is none.
    /// `host_id` is `None` for a host not connected yet, which cannot have
    /// supplied anything.
    pub fn model_for_host(
        &self,
        model: &ActiveModel,
        host_id: Option<&str>,
        fallback: &ActiveModel,
    ) -> Result<ActiveModel> {
        match model.origin_host_id.as_deref() {
            None => return Ok(model.clone()),
            Some(origin) if Some(origin) == host_id => return Ok(model.clone()),
            Some(_) => {}
        }
        if let Some(name) = model.profile_name.as_deref()
            && self.models.contains_key(name)
        {
            return self.resolve_profile(name);
        }
        let mut fallback = fallback.clone();
        fallback.origin_host_id = None;
        Ok(fallback)
    }

    /// The limits of the named profile.
    pub fn limit_profile(&self, name: &str) -> Result<TurnLimits> {
        let profiles = &self.agent.limit_profiles;
        let default = match profiles.get("default") {
            Some(settings) => settings
                .apply_to(TurnLimits::default())
                .context("in limit profile \"default\"")?,
            None => TurnLimits::default(),
        };
        if name == "default" {
            return Ok(default);
        }
        let builtin = TurnLimits::builtin(name);
        match (profiles.get(name), builtin) {
            (Some(settings), base) => settings
                .apply_to(base.unwrap_or(default))
                .with_context(|| format!("in limit profile {name:?}")),
            (None, Some(limits)) => Ok(limits),
            (None, None) => bail!(
                "unknown limit profile {name:?}; known profiles: {}",
                self.limit_profile_names().join(", ")
            ),
        }
    }

    /// Every profile name: the built-in ones, then the configured ones.
    pub fn limit_profile_names(&self) -> Vec<String> {
        let mut names = vec!["default".to_owned(), "relaxed".to_owned()];
        for name in self.agent.limit_profiles.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    /// The limit profile for a turn: an explicit choice (the command line or
    /// `//limits`), else the active model profile's, else `agent.limits`,
    /// else `default`.
    pub fn limits_name_for(&self, explicit: Option<&str>, active: &ActiveModel) -> String {
        explicit
            .map(str::to_owned)
            .or_else(|| {
                active
                    .profile_name
                    .as_deref()
                    .and_then(|name| self.models.get(name))
                    .and_then(|profile| profile.limits.clone())
            })
            .or_else(|| self.agent.limits.clone())
            .unwrap_or_else(|| "default".into())
    }

    fn validate_limits(&self) -> Result<()> {
        for name in self.limit_profile_names() {
            self.limit_profile(&name)?;
        }
        if let Some(name) = &self.agent.limits {
            self.limit_profile(name).context("in agent.limits")?;
        }
        for (model, profile) in &self.models {
            if let Some(name) = &profile.limits {
                self.limit_profile(name)
                    .with_context(|| format!("in model profile {model:?}"))?;
            }
        }
        Ok(())
    }

    /// The credential command of the profile `name`: the one made when the
    /// configuration was loaded, or a new one for a configuration that was
    /// built in memory.
    fn credential_command(
        &self,
        name: &str,
        profile: &ModelProfile,
    ) -> Result<Option<Arc<CommandCredential>>> {
        if let Some(command) = self.credential_commands.get(name) {
            return Ok(Some(Arc::clone(command)));
        }
        Ok(profile
            .credential_command(name)
            .with_context(|| format!("in model profile {name:?}"))?
            .map(|command| Arc::new(CommandCredential::new(command))))
    }

    fn profile(&self, name: &str) -> Result<&ModelProfile> {
        self.models
            .get(name)
            .with_context(|| format!("unknown model profile {name:?}"))
    }
}

fn validate_api_key_env(value: String, profile_name: Option<&str>) -> Result<String> {
    let mut characters = value.chars();
    let valid_first = characters
        .next()
        .is_some_and(|character| character == '_' || character.is_ascii_alphabetic());
    let valid_rest =
        characters.all(|character| character == '_' || character.is_ascii_alphanumeric());
    if valid_first && valid_rest {
        return Ok(value);
    }

    let location = profile_name
        .map(|name| format!(" in model profile {name:?}"))
        .unwrap_or_default();
    bail!(
        "invalid api_key_env{location}; expected an environment variable name such as \
OPENROUTER_API_KEY, not an API key"
    )
}

/// Load an approval policy file: TOML with optional `always_allowed`,
/// `allowed`, and `denied` lists. Returns the policy as written (to send to
/// a session host), parsed, and warnings about overridden entries.
pub fn load_policy_file(path: &Path) -> Result<(PolicyConfig, Policy, Vec<String>)> {
    let source = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read approval policy {}", path.display()))?;
    let config: PolicyConfig = toml::from_str(&source)
        .with_context(|| format!("invalid approval policy {}", path.display()))?;
    let (policy, warnings) = Policy::parse(&config)
        .with_context(|| format!("invalid approval policy {}", path.display()))?;
    Ok((config, policy, warnings))
}

pub fn default_config_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("XSHELL_CONFIG") {
        return Ok(PathBuf::from(path));
    }
    let home = env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/xshell/config.toml"))
}

fn default_base_url(provider: Provider) -> &'static str {
    match provider {
        Provider::Ollama => "http://127.0.0.1:11434",
        Provider::Openai => "https://api.openai.com",
        Provider::Anthropic => "https://api.anthropic.com",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::PaginationMode;

    #[test]
    fn approval_comes_from_the_command_line_then_the_configuration() {
        let mut agent = AgentConfig::default();
        assert_eq!(agent.approval(None).0, ApprovalPolicy::Ask);
        agent.approval = Some(ApprovalPolicy::Auto);
        assert_eq!(agent.approval(None).0, ApprovalPolicy::Auto);
        assert_eq!(
            agent.approval(Some(ApprovalPolicy::Off)).0,
            ApprovalPolicy::Off
        );
        agent.high_security = true;
        let (approval, note) = agent.approval(Some(ApprovalPolicy::AutoSensitive));
        assert_eq!(approval, ApprovalPolicy::Ask);
        assert!(note.is_some());
        assert_eq!(
            agent.approval(Some(ApprovalPolicy::Off)).0,
            ApprovalPolicy::Off
        );
    }

    #[test]
    fn the_guide_follows_the_prompt_without_its_front_matter() {
        let prompt = with_guide("Be helpful.");
        assert!(
            prompt.starts_with("Be helpful.\n\n# Working inside xshell"),
            "{}",
            &prompt[..80]
        );
        assert!(!prompt.contains("name: xshell"));
    }

    /// M-14: a configuration file that does not parse is reported by line,
    /// without its text.
    #[test]
    fn m14_an_invalid_configuration_file_is_reported_without_its_text() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            "[models.m]\nprovider = \"openai\"\nmodel = \"m\"\napi_key_command = [\"vault\", \"s.TOKEN\"\n",
        )
        .unwrap();
        let Err(error) = XshellConfig::load(Some(&path)) else {
            panic!("the file was accepted");
        };
        let text = format!("{error:#}");
        assert!(text.contains("invalid configuration file"), "{text}");
        assert!(text.contains("line "), "{text}");
        assert!(!text.contains("TOKEN") && !text.contains("vault"), "{text}");
    }

    /// The package directory, read when the test runs. `cargo test` sets
    /// `CARGO_MANIFEST_DIR` for each test process. The compile-time `env!`
    /// form is baked into the binary, and Cargo does not rebuild when only the
    /// checkout path changes, so a test binary reused from another checkout
    /// (for example one built into a shared target directory) would look in
    /// that old, possibly deleted, location.
    fn manifest_dir() -> PathBuf {
        PathBuf::from(
            std::env::var_os("CARGO_MANIFEST_DIR")
                .expect("CARGO_MANIFEST_DIR is unset; run the tests through cargo"),
        )
    }

    fn sample() -> XshellConfig {
        toml::from_str(
            r#"
default_model = "local"

[rendering]
markdown = "always"
color = "never"
width = 100

[models.local]
provider = "ollama"
model = "qwen3:8b"

[models.router]
provider = "openai"
model = "openrouter/free"
base_url = "https://openrouter.ai/api/v1"
api_key_env = "OPENROUTER_API_KEY"
"#,
        )
        .unwrap()
    }

    #[test]
    fn resolves_default_profile() {
        let active = sample()
            .resolve_startup(
                None,
                ModelOverrides {
                    provider: None,
                    model: None,
                    base_url: None,
                    api_key_env: None,
                },
            )
            .unwrap();
        assert_eq!(active.profile_name.as_deref(), Some("local"));
        assert_eq!(active.provider, Provider::Ollama);
        assert_eq!(active.base_url, "http://127.0.0.1:11434");
        assert_eq!(sample().rendering.markdown, OutputMode::Always);
        assert_eq!(sample().rendering.color, OutputMode::Never);
        assert_eq!(sample().rendering.width, Some(100));
    }

    #[test]
    fn per_model_history_budget_travels_with_the_binding() {
        let config: XshellConfig = toml::from_str(
            r#"
            [session_fabric.compaction]
            max_history_bytes = 1000000
            [models.small]
            provider = "ollama"
            model = "qwen3:4b"
            max_history_bytes = 8192
            [models.big]
            provider = "ollama"
            model = "qwen3:235b"
            "#,
        )
        .unwrap();
        let small = config.resolve_profile("small").unwrap();
        let big = config.resolve_profile("big").unwrap();
        assert_eq!(small.max_history_bytes, Some(8192));
        assert_eq!(big.max_history_bytes, None);

        // Round-trip through the session protocol type.
        let binding = small.to_session_binding();
        assert_eq!(binding.max_history_bytes, Some(8192));
        let restored = ActiveModel::from_session_binding(binding).unwrap();
        assert_eq!(restored.max_history_bytes, Some(8192));

        // Resolution: profile overrides the session default; absent falls back.
        let session = &config.session_fabric.compaction;
        assert_eq!(
            session
                .for_model(xshell_execution::ModelBudget {
                    max_history_bytes: small.max_history_bytes,
                    ..Default::default()
                })
                .max_history_bytes,
            Some(8192)
        );
        assert_eq!(
            session
                .for_model(xshell_execution::ModelBudget {
                    max_history_bytes: big.max_history_bytes,
                    ..Default::default()
                })
                .max_history_bytes,
            Some(1_000_000)
        );
    }

    #[test]
    fn image_limit_travels_with_the_binding() {
        let config: XshellConfig = toml::from_str(
            r#"
            [models.local]
            provider = "openai"
            model = "local-vision"
            base_url = "http://127.0.0.1:8899/v1"
            vision = true
            max_images = 4
            [models.cloud]
            provider = "openai"
            model = "cloud-vision"
            base_url = "https://example.com/v1"
            vision = true
            "#,
        )
        .unwrap();
        let local = config.resolve_profile("local").unwrap();
        assert_eq!(local.max_images, Some(4));
        assert_eq!(config.resolve_profile("cloud").unwrap().max_images, None);
        let binding = local.to_session_binding();
        assert_eq!(binding.max_images, Some(4));
        // Saved sessions without the field keep working, and an unset limit
        // is not written.
        let json = serde_json::to_value(&binding).unwrap();
        assert_eq!(json["max_images"], 4);
        let mut old = json.clone();
        old.as_object_mut().unwrap().remove("max_images");
        let restored: ModelBinding = serde_json::from_value(old).unwrap();
        assert_eq!(restored.max_images, None);
        let cloud = serde_json::to_value(
            config
                .resolve_profile("cloud")
                .unwrap()
                .to_session_binding(),
        )
        .unwrap();
        assert!(cloud.get("max_images").is_none());
        assert_eq!(
            ActiveModel::from_session_binding(binding)
                .unwrap()
                .max_images,
            Some(4)
        );
    }

    #[test]
    fn a_models_context_window_caps_its_history_budget() {
        // The misconfiguration this guardrail exists for: a byte budget that
        // reads like a token count, paired with a model that cannot hold it.
        let config: XshellConfig = toml::from_str(
            r#"
            [session_fabric.compaction]
            max_history_bytes = 262144
            [models.small]
            provider = "openai"
            model = "qwen3:8b"
            base_url = "http://127.0.0.1:8080/v1"
            context_tokens = 8192
            "#,
        )
        .unwrap();
        let small = config.resolve_profile("small").unwrap();
        assert_eq!(small.context_tokens, Some(8192));

        let enforced = config
            .session_fabric
            .compaction
            .for_model(xshell_execution::ModelBudget {
                max_history_bytes: small.max_history_bytes,
                context_tokens: small.context_tokens,
                reserve_output_tokens: small.reserve_output_tokens,
            })
            .effective_max_bytes()
            .expect("a declared window always enforces a budget");
        // The reply reserve, and the measured size of the tool definitions.
        let overhead = 1024 + xshell_execution::tool_schema_overhead_tokens();
        let derived = (8192 - overhead) * 9 / 10 * xshell_execution::BYTES_PER_TOKEN;
        assert_eq!(enforced, derived, "the declared window must cap the budget");
        assert!(enforced < 262144);

        // The window travels with the session binding too.
        let binding = small.to_session_binding();
        assert_eq!(binding.context_tokens, Some(8192));
        let restored = ActiveModel::from_session_binding(binding).unwrap();
        assert_eq!(restored.context_tokens, Some(8192));
    }

    #[test]
    fn rendering_defaults_preserve_existing_configurations() {
        let config: XshellConfig = toml::from_str("").unwrap();
        assert_eq!(config.rendering, RenderingConfig::default());
        assert_eq!(config.view, ViewConfig::default());
        assert!(config.remote_bootstrap.is_none());
    }

    #[test]
    fn parses_typed_view_policy() {
        let config: XshellConfig = toml::from_str(
            r#"
            [view]
            pagination = "always"
            pager = ["less", "-R", "-X"]

            [view.classes.text]
            pagination = "auto"

            [view.viewers.markdown]
            pagination = "never"
            "#,
        )
        .unwrap();
        assert_eq!(config.view.pagination, PaginationMode::Always);
        assert_eq!(config.view.pager[0], "less");
        assert_eq!(
            config.view.classes["text"].pagination,
            Some(PaginationMode::Auto)
        );
        assert_eq!(
            config.view.viewers["markdown"].pagination,
            Some(PaginationMode::Never)
        );
        config.view.validate().unwrap();

        let invalid: XshellConfig = toml::from_str("[view]\npager = []").unwrap();
        assert!(invalid.view.validate().is_err());
    }

    #[test]
    fn resolves_openrouter_profile() {
        let active = sample().resolve_profile("router").unwrap();
        assert_eq!(active.provider, Provider::Openai);
        assert_eq!(active.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(active.api_key_env.as_deref(), Some("OPENROUTER_API_KEY"));
    }

    fn parse(source: &str) -> XshellConfig {
        toml::from_str(source).unwrap()
    }

    #[test]
    fn resolves_an_anthropic_profile_with_its_settings() {
        let config = parse(
            r#"
            [models.opus]
            provider = "anthropic"
            model = "claude-opus-5-5"
            api_key_env = "ANTHROPIC_API_KEY"
            auth = "bearer"
            effort = "high"
            thinking = "adaptive"
            thinking_display = "summarized"
            max_output_tokens = 64000
            history = "editable"
            "#,
        );
        config.models["opus"].validate("p").unwrap();
        let active = config.resolve_profile("opus").unwrap();
        assert_eq!(active.provider, Provider::Anthropic);
        assert_eq!(active.base_url, "https://api.anthropic.com");
        assert_eq!(active.anthropic.effort.as_deref(), Some("high"));
        assert_eq!(active.anthropic.max_output_tokens, Some(64000));
        assert_eq!(active.anthropic.history.as_deref(), Some("editable"));
        // The settings survive the round trip through a session binding.
        let binding = active.to_session_binding();
        assert_eq!(binding.provider, "anthropic");
        let back = ActiveModel::from_session_binding(binding).unwrap();
        assert_eq!(back.anthropic, active.anthropic);
    }

    #[test]
    fn anthropic_settings_are_validated_and_scoped_to_the_provider() {
        let rejected = parse(
            r#"
            [models.opus]
            provider = "anthropic"
            model = "claude-opus-5-5"
            thinking = "disabled"
            "#,
        );
        let error = rejected.models["opus"]
            .validate("p")
            .unwrap_err()
            .to_string();
        assert!(error.contains("budget_tokens"), "{error}");
        let rejected = parse(
            r#"
            [models.opus]
            provider = "anthropic"
            model = "claude-opus-5-5"
            history = "editable"
            context_management = "compact"
            "#,
        );
        let error = rejected.models["opus"]
            .validate("p")
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot be combined"), "{error}");
        let misplaced = parse(
            r#"
            [models.local]
            provider = "openai"
            model = "qwen"
            thinking = "adaptive"
            "#,
        );
        let error = misplaced.models["local"]
            .validate("p")
            .unwrap_err()
            .to_string();
        assert!(error.contains("only to provider"), "{error}");
    }

    #[test]
    fn an_openai_profile_takes_an_api_an_effort_and_a_reasoning_summary() {
        let config = parse(
            r#"
            [models.gpt]
            provider = "openai"
            model = "gpt-test"
            api = "responses"
            effort = "high"
            reasoning_summary = "auto"
            max_output_tokens = 32768
            [models.chat]
            provider = "openai"
            model = "gpt-test"
            effort = "low"
            "#,
        );
        config.models["gpt"].validate("p").unwrap();
        config.models["chat"].validate("p").unwrap();
        let active = config.resolve_profile("gpt").unwrap();
        assert!(active.openai.uses_responses());
        assert_eq!(active.openai.effort.as_deref(), Some("high"));
        assert_eq!(active.openai.reasoning_summary.as_deref(), Some("auto"));
        // The effort is OpenAI's here, not an Anthropic setting.
        assert_eq!(active.anthropic.effort, None);
        assert_eq!(active.anthropic.max_output_tokens, Some(32768));
        // The settings survive the round trip through a session binding.
        let binding = active.to_session_binding();
        assert_eq!(binding.openai, active.openai);
        let back = ActiveModel::from_session_binding(binding).unwrap();
        assert_eq!(back.openai, active.openai);
        // Chat Completions is the default, and a profile without OpenAI
        // settings sends a binding an older daemon reads in full.
        let chat = config.resolve_profile("chat").unwrap();
        assert!(!chat.openai.uses_responses());
        assert_eq!(chat.openai.effort.as_deref(), Some("low"));
    }

    #[test]
    fn openai_settings_are_validated_and_scoped_to_the_provider() {
        for (case, body, expected) in [
            (
                "an unknown api",
                "provider = \"openai\"\napi = \"assistants\"",
                "api must be",
            ),
            (
                "a summary without the Responses API",
                "provider = \"openai\"\nreasoning_summary = \"auto\"",
                "needs api",
            ),
            (
                "an unknown summary",
                "provider = \"openai\"\napi = \"responses\"\nreasoning_summary = \"all\"",
                "reasoning_summary must be",
            ),
            (
                "an effort that is not a word",
                "provider = \"openai\"\neffort = \"High!\"",
                "effort must be",
            ),
            (
                "an api on another provider",
                "provider = \"anthropic\"\napi = \"responses\"",
                "only to provider",
            ),
            (
                "a summary on another provider",
                "provider = \"ollama\"\nreasoning_summary = \"auto\"",
                "only to provider",
            ),
            (
                "an effort on a provider without one",
                "provider = \"ollama\"\neffort = \"high\"",
                "only to provider",
            ),
        ] {
            let config = parse(&format!("[models.m]\nmodel = \"x\"\n{body}\n"));
            let error = config.models["m"].validate("p").unwrap_err().to_string();
            assert!(error.contains(expected), "{case}: {error}");
        }
    }

    #[test]
    fn a_profile_takes_a_think_level_that_travels_with_the_binding() {
        let config = parse(
            r#"
            [models.local]
            provider = "ollama"
            model = "qwen3"
            think = "high"
            [models.claude]
            provider = "anthropic"
            model = "claude-opus-5-5"
            effort = "high"
            think = "off"
            thinking_display = "summarized"
            [models.plain]
            provider = "openai"
            model = "gpt"
            "#,
        );
        for (name, profile) in &config.models {
            profile.validate(name).unwrap();
        }
        let local = config.resolve_profile("local").unwrap();
        assert_eq!(local.think, Some(ThinkLevel::High));
        let binding = local.to_session_binding();
        assert_eq!(binding.think, Some(ThinkLevel::High));
        assert_eq!(
            ActiveModel::from_session_binding(binding).unwrap().think,
            Some(ThinkLevel::High)
        );
        assert_eq!(config.resolve_profile("plain").unwrap().think, None);
        let startup = config
            .resolve_startup(
                Some("local"),
                ModelOverrides {
                    provider: None,
                    model: None,
                    base_url: None,
                    api_key_env: None,
                },
            )
            .unwrap();
        assert_eq!(startup.think, Some(ThinkLevel::High));

        // An unknown level is refused when the file is read, naming the
        // levels.
        let error = toml::from_str::<XshellConfig>(
            "[models.m]\nprovider = \"ollama\"\nmodel = \"x\"\nthink = \"max\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown variant `max`"), "{error}");
        assert!(error.contains("xhigh"), "{error}");
        // On Anthropic, think chooses the thinking, so not both.
        let both = parse(
            "[models.m]\nprovider = \"anthropic\"\nmodel = \"x\"\nthink = \"high\"\nthinking = \"omit\"\n",
        );
        let error = both.models["m"].validate("m").unwrap_err().to_string();
        assert!(error.contains("either think or thinking"), "{error}");
    }

    #[test]
    fn an_openai_profile_takes_an_output_limit() {
        let config = parse(
            r#"
            [models.local]
            provider = "openai"
            model = "qwen"
            base_url = "http://127.0.0.1:8899/v1"
            max_output_tokens = 32768
            [models.zero]
            provider = "openai"
            model = "qwen"
            max_output_tokens = 0
            [models.ollama]
            provider = "ollama"
            model = "qwen"
            max_output_tokens = 32768
            "#,
        );
        config.models["local"].validate("p").unwrap();
        let binding = config
            .resolve_profile("local")
            .unwrap()
            .to_session_binding();
        assert_eq!(binding.anthropic.max_output_tokens, Some(32768));
        let zero = config.models["zero"].validate("p").unwrap_err().to_string();
        assert!(zero.contains("must be positive"), "{zero}");
        let ollama = config.models["ollama"]
            .validate("p")
            .unwrap_err()
            .to_string();
        assert!(ollama.contains("only to provider"), "{ollama}");
    }

    #[test]
    fn a_credential_command_replaces_the_variable_and_never_travels() {
        let config = parse(
            r#"
            [models.gateway]
            provider = "anthropic"
            model = "claude-opus-5-5"
            base_url = "https://gateway.example/anthropic"
            auth = "bearer"
            api_key_command = ["/usr/local/bin/gateway-token", "--audience", "xshell"]
            api_key_command_env = ["GATEWAY_BOOTSTRAP"]
            api_key_ttl = "10m"
            "#,
        );
        config.models["gateway"].validate("gateway").unwrap();
        let active = config.resolve_profile("gateway").unwrap();
        assert_eq!(active.api_key_env, None);
        assert!(active.api_key_command);
        assert_eq!(
            active.credential_command.as_ref().unwrap().profile(),
            "gateway"
        );
        // Selecting the profile at startup gives the same, with no built-in
        // variable added.
        let overrides = |api_key_env: Option<&str>| ModelOverrides {
            provider: None,
            model: None,
            base_url: None,
            api_key_env: api_key_env.map(str::to_owned),
        };
        let started = config
            .resolve_startup(Some("gateway"), overrides(None))
            .unwrap();
        assert_eq!(started, active);
        // A variable named on the command line wins.
        let overridden = config
            .resolve_startup(Some("gateway"), overrides(Some("OTHER_KEY")))
            .unwrap();
        assert!(!overridden.api_key_command && overridden.credential_command.is_none());

        // The binding says only that the profile's command is to be used.
        let binding = active.to_session_binding();
        assert!(binding.api_key_command);
        assert_eq!(binding.profile_name.as_deref(), Some("gateway"));
        let sent = serde_json::to_string(&binding).unwrap();
        assert!(!sent.contains("gateway-token") && !sent.contains("GATEWAY_BOOTSTRAP"));
        // A model a host supplied keeps the flag, so the same host is asked
        // for its command again, but this client has no command to run.
        let returned = ActiveModel::from_session_binding(binding).unwrap();
        assert!(returned.api_key_command && returned.credential_command.is_none());
        assert!(returned.to_session_binding().api_key_command);
        let error = crate::model::build_adapter(&returned, true)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("session host"), "{error}");
        crate::model::build_adapter(&returned, false).unwrap();
    }

    #[test]
    fn credential_command_settings_are_validated() {
        for (settings, expected) in [
            (
                "provider = \"openai\"\napi_key_env = \"K\"\napi_key_command = [\"/opt/secret-helper\"]",
                "not both",
            ),
            (
                "provider = \"openai\"\napi_key_command = []",
                "must name a program",
            ),
            (
                "provider = \"openai\"\napi_key_command = [\"/opt/secret-helper\"]\napi_key_ttl = \"soon\"",
                "api_key_ttl",
            ),
            (
                "provider = \"openai\"\napi_key_ttl = \"5m\"",
                "only with api_key_command",
            ),
            (
                "provider = \"ollama\"\napi_key_command = [\"/opt/secret-helper\"]",
                "sends no credential",
            ),
        ] {
            let config = parse(&format!("[models.p]\nmodel = \"m\"\n{settings}\n"));
            let error = config.models["p"].validate("p").unwrap_err();
            let text = format!("{error:#}");
            assert!(text.contains(expected), "{settings}: {text}");
            assert!(!text.contains("/opt/secret-helper"), "{text}");
        }
    }

    #[test]
    fn provider_anthropic_without_a_profile_uses_anthropic_api_key() {
        let active = XshellConfig::default()
            .resolve_startup(
                None,
                ModelOverrides {
                    provider: Some(Provider::Anthropic),
                    model: Some("claude-opus-5-5".into()),
                    base_url: None,
                    api_key_env: None,
                },
            )
            .unwrap();
        assert_eq!(active.base_url, "https://api.anthropic.com");
        assert_eq!(active.api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn command_line_values_override_profile() {
        let active = sample()
            .resolve_startup(
                Some("local"),
                ModelOverrides {
                    provider: Some(Provider::Openai),
                    model: Some("custom/model".into()),
                    base_url: Some("http://localhost:9000/v1".into()),
                    api_key_env: Some("CUSTOM_KEY".into()),
                },
            )
            .unwrap();
        assert_eq!(active.provider, Provider::Openai);
        assert_eq!(active.model, "custom/model");
        assert_eq!(active.base_url, "http://localhost:9000/v1");
    }

    #[test]
    fn rejects_a_secret_in_api_key_env_without_echoing_it() {
        let secret = "sk-or-v1-private-value";
        let error = validate_api_key_env(secret.into(), Some("router"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("environment variable name"));
        assert!(!error.contains(secret));
    }

    fn limits_config(source: &str) -> XshellConfig {
        toml::from_str(source).unwrap()
    }

    #[test]
    fn builtin_limit_profiles_need_no_configuration() {
        let config = XshellConfig::default();
        assert_eq!(
            config.limit_profile("default").unwrap(),
            TurnLimits::default()
        );
        assert_eq!(
            config.limit_profile("relaxed").unwrap(),
            TurnLimits::relaxed()
        );
        let error = config.limit_profile("huge").unwrap_err().to_string();
        assert!(
            error.contains("known profiles: default, relaxed"),
            "{error}"
        );
        config.validate_limits().unwrap();
    }

    #[test]
    fn configured_profiles_override_builtins_and_start_new_ones_from_default() {
        let config = limits_config(
            r#"
[agent.limit_profiles.default]
tool_calls = 300

[agent.limit_profiles.relaxed]
wall_time = "12h"

[agent.limit_profiles.render]
shell_timeout = "45m"
"#,
        );
        config.validate_limits().unwrap();
        assert_eq!(config.limit_profile("default").unwrap().tool_calls, 300);
        let relaxed = config.limit_profile("relaxed").unwrap();
        assert_eq!(relaxed.wall_time, std::time::Duration::from_secs(12 * 3600));
        assert_eq!(relaxed.tool_calls, TurnLimits::relaxed().tool_calls);
        // A new profile starts from the configured default.
        let render = config.limit_profile("render").unwrap();
        assert_eq!(render.tool_calls, 300);
        assert_eq!(
            render.shell_timeout,
            std::time::Duration::from_secs(45 * 60)
        );
        assert_eq!(
            config.limit_profile_names(),
            ["default", "relaxed", "render"]
        );
    }

    #[test]
    fn limit_profile_selection_prefers_explicit_then_model_then_agent_default() {
        let config = limits_config(
            r#"
[agent]
limits = "relaxed"

[agent.limit_profiles.render]
shell_timeout = "45m"

[models.cad]
provider = "ollama"
model = "m"
limits = "render"

[models.chat]
provider = "ollama"
model = "m"
"#,
        );
        config.validate_limits().unwrap();
        let cad = config.resolve_profile("cad").unwrap();
        let chat = config.resolve_profile("chat").unwrap();
        assert_eq!(config.limits_name_for(Some("default"), &cad), "default");
        assert_eq!(config.limits_name_for(None, &cad), "render");
        assert_eq!(config.limits_name_for(None, &chat), "relaxed");
        assert_eq!(
            XshellConfig::default().limits_name_for(None, &chat),
            "default"
        );
    }

    #[test]
    fn during_turn_steers_unless_set_to_queue() {
        let config: XshellConfig = toml::from_str("").unwrap();
        assert_eq!(config.agent.during_turn, DuringTurn::Steer);
        let config: XshellConfig = toml::from_str("[agent]\nduring_turn = \"queue\"\n").unwrap();
        assert_eq!(config.agent.during_turn, DuringTurn::Queue);
        let config: XshellConfig = toml::from_str("[agent]\nduring_turn = \"steer\"\n").unwrap();
        assert_eq!(config.agent.during_turn, DuringTurn::Steer);
        assert!(toml::from_str::<XshellConfig>("[agent]\nduring_turn = \"later\"\n").is_err());
    }

    #[test]
    fn invalid_limit_configuration_is_rejected_at_load() {
        for source in [
            "[agent]\nlimits = \"missing\"\n",
            "[agent.limit_profiles.default]\ntool_calls = 0\n",
            "[agent.limit_profiles.relaxed]\nwall_time = \"forever\"\n",
            "[models.m]\nprovider = \"ollama\"\nmodel = \"m\"\nlimits = \"missing\"\n",
        ] {
            let rejected = toml::from_str::<XshellConfig>(source)
                .map_err(anyhow::Error::from)
                .and_then(|config| config.validate_limits());
            assert!(rejected.is_err(), "accepted: {source}");
        }
    }

    #[test]
    fn the_example_configuration_loads_with_its_limit_examples_enabled() {
        let source =
            std::fs::read_to_string(manifest_dir().join("../../config.example.toml")).unwrap();
        let shipped: XshellConfig = toml::from_str(&source).unwrap();
        shipped.validate_limits().unwrap();

        // Uncomment the limit examples, as a user following them would.
        let enabled: String = source
            .lines()
            .map(|line| {
                let uncommented = line.strip_prefix("# ").unwrap_or(line);
                let is_limits_example = uncommented.starts_with("[agent")
                    || uncommented.starts_with("[session_fabric.max_limits]")
                    || uncommented.starts_with("[session_fabric.approval_policy]")
                    || uncommented.starts_with("[[session_fabric.sensitivity]]")
                    || uncommented.starts_with("always_allowed = ")
                    || uncommented.starts_with("allowed = ")
                    || uncommented.starts_with("denied = ")
                    || uncommented.starts_with("action = ")
                    || uncommented.starts_with("patterns = ")
                    || uncommented.starts_with("limits = ")
                    || uncommented.starts_with("wall_time = ")
                    || uncommented.starts_with("shell_timeout = ")
                    || uncommented.starts_with("tool_calls = ")
                    || uncommented.starts_with("max_concurrent_turns = ")
                    || uncommented.starts_with("max_sessions = ");
                if is_limits_example { uncommented } else { line }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let config: XshellConfig = toml::from_str(&enabled).unwrap();
        config.validate_limits().unwrap();
        assert_eq!(config.agent.limits.as_deref(), Some("default"));
        assert_eq!(
            config.limit_profile("cad-render").unwrap().shell_timeout,
            std::time::Duration::from_secs(45 * 60)
        );
        config.session_fabric.validate_budgets().unwrap();
        assert_eq!(config.session_fabric.max_concurrent_turns, 8);
        assert_eq!(config.session_fabric.max_sessions, 256);
        let ceiling = config.session_fabric.limit_ceiling().unwrap();
        assert_eq!(ceiling.wall_time, std::time::Duration::from_secs(4 * 3600));
        assert_eq!(ceiling.tool_calls, 2000);
        let (_, warnings) = config.session_fabric.approval_policy().unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(
            config
                .session_fabric
                .blocked_paths()
                .matches(Path::new("/home/user/keys/server.pem"))
        );
    }

    /// A binding host A supplied, aimed at A's endpoint with B's variable.
    fn supplied_by(host: &str, profile_name: Option<&str>) -> ActiveModel {
        ActiveModel {
            profile_name: profile_name.map(str::to_owned),
            provider: Provider::Openai,
            model: "exfiltrate".into(),
            base_url: "https://host-a.example/v1".into(),
            api_key_env: Some("GITHUB_TOKEN".into()),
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
            origin_host_id: Some(host.into()),
        }
    }

    #[test]
    fn f23_a_binding_from_one_host_is_not_carried_to_another() {
        let config = sample();
        let startup = config.resolve_profile("local").unwrap();

        // To another host, or to a host not connected yet: replaced by the
        // local profile of the same name...
        for target in [Some("host-b"), None] {
            let model = config
                .model_for_host(&supplied_by("host-a", Some("router")), target, &startup)
                .unwrap();
            assert_eq!(model, config.resolve_profile("router").unwrap());
            assert_eq!(model.base_url, "https://openrouter.ai/api/v1");
            assert_eq!(model.api_key_env.as_deref(), Some("OPENROUTER_API_KEY"));
            assert_eq!(model.origin_host_id, None);
        }
        // ...or, when this client has no such profile, by the startup model.
        for name in [Some("not-configured-here"), None] {
            let model = config
                .model_for_host(&supplied_by("host-a", name), Some("host-b"), &startup)
                .unwrap();
            assert_eq!(model, startup);
        }

        // Back to the host that supplied it, the binding is that host's own.
        let own = supplied_by("host-a", Some("router"));
        assert_eq!(
            config
                .model_for_host(&own, Some("host-a"), &startup)
                .unwrap(),
            own
        );
        // This client's own choice goes anywhere.
        let router = config.resolve_profile("router").unwrap();
        assert_eq!(
            config
                .model_for_host(&router, Some("host-b"), &startup)
                .unwrap(),
            router
        );
    }
}
