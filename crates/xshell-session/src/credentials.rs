//! Which provider credentials a daemon may send, and where.
//!
//! A session's [`ModelBinding`] comes from a client. A binding that names a
//! credential variable (`api_key_env`) makes the daemon read that variable
//! from its own environment and send it as a bearer token to the binding's
//! `base_url`, so the daemon accepts that pair only when its own
//! configuration declares it: a `[models.NAME]` profile with the same
//! provider, endpoint, and variable. A binding with no credential may name
//! any endpoint; it sends the conversation there, as the client asked, but
//! no secret of the daemon's.
//!
//! A binding may instead ask for a profile's credential command
//! (`api_key_command`). It can only name the profile: the command comes from
//! the daemon's own configuration, and the daemon runs it only for the
//! provider and endpoint that profile declares. A client that could supply
//! the command would be asking the daemon to run a program outside every
//! approval and sandbox.

use crate::ModelBinding;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use xshell_execution::{
    CommandCredential, CredentialCommandSpec, DEFAULT_CREDENTIAL_TTL, parse_duration,
};

/// The endpoint a provider uses when a profile names none. The client
/// resolves profiles the same way, so a profile without `base_url` matches
/// the binding the client derives from it.
pub fn default_model_base_url(provider: &str) -> Option<&'static str> {
    match provider {
        "ollama" => Some("http://127.0.0.1:11434"),
        "openai" => Some("https://api.openai.com"),
        "anthropic" => Some("https://api.anthropic.com"),
        _ => None,
    }
}

/// The variables the client uses for `--provider openai` and `--provider
/// anthropic` when no profile is selected. Each is allowed only with its
/// provider's own endpoint.
const BUILTIN_KEY_ENVS: [(&str, &str); 2] = [
    ("openai", "OPENAI_API_KEY"),
    ("anthropic", "ANTHROPIC_API_KEY"),
];

/// The parts of a `[models.NAME]` profile the daemon reads. The client owns
/// the full profile format and validates it; the daemon ignores the rest.
#[derive(Debug, Clone, Deserialize)]
pub struct ConfiguredModel {
    pub provider: String,
    /// The model's name, for a recap made with this profile.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key_command: Option<Vec<String>>,
    #[serde(default)]
    pub api_key_command_env: Vec<String>,
    #[serde(default)]
    pub api_key_ttl: Option<String>,
}

/// Parse a configuration file's TOML. An error gives the line, the column
/// and what was wrong, and never quotes the file.
///
/// The `toml` error prints the offending line, and names a string of the
/// wrong type by its value. Either can be an `api_key_command` argument that
/// holds a token, and the error goes to the terminal or the service log
/// (M-14).
pub fn parse_config_toml<T: serde::de::DeserializeOwned>(source: &str) -> Result<T> {
    toml::from_str(source).map_err(|error| {
        let message = without_string_values(error.message());
        match error.span() {
            Some(span) => {
                let before = source.get(..span.start).unwrap_or(source);
                let line = before.matches('\n').count() + 1;
                let column = before
                    .rsplit('\n')
                    .next()
                    .map_or(0, |last| last.chars().count())
                    + 1;
                anyhow::anyhow!("line {line}, column {column}: {message}")
            }
            None => anyhow::anyhow!("{message}"),
        }
    })
}

/// `message` with each `string "…"` (how serde names an unexpected string)
/// replaced by `a string`.
fn without_string_values(message: &str) -> String {
    const MARKER: &str = "string \"";
    let mut clean = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(start) = rest.find(MARKER) {
        clean.push_str(&rest[..start]);
        clean.push_str("a string");
        let value = &rest[start + MARKER.len()..];
        // The value is written as a Rust string literal: it ends at the
        // first quote that no backslash escapes.
        let mut escaped = false;
        let end = value.char_indices().find_map(|(index, character)| {
            if escaped {
                escaped = false;
                None
            } else if character == '\\' {
                escaped = true;
                None
            } else {
                (character == '"').then_some(index + 1)
            }
        });
        rest = end.map_or("", |end| &value[end..]);
    }
    clean.push_str(rest);
    clean
}

/// Check a profile's credential command settings and return the command, or
/// `None` when the profile has none.
///
/// - `api_key_command` is a non-empty argv, and excludes `api_key_env`.
/// - `api_key_command_env` names environment variables.
/// - `api_key_ttl` is a duration such as `"5m"`; the default is
///   [`DEFAULT_CREDENTIAL_TTL`].
///
/// No error shows the argv, which may hold a secret.
pub fn credential_command_spec(
    profile: &str,
    api_key_env: Option<&str>,
    argv: Option<&[String]>,
    env: &[String],
    ttl: Option<&str>,
) -> Result<Option<CredentialCommandSpec>> {
    let Some(argv) = argv else {
        if !env.is_empty() || ttl.is_some() {
            bail!("api_key_command_env and api_key_ttl apply only with api_key_command");
        }
        return Ok(None);
    };
    if api_key_env.is_some() {
        bail!("set either api_key_env or api_key_command, not both");
    }
    if argv.first().is_none_or(String::is_empty) {
        bail!("api_key_command must name a program, as a list such as [\"/usr/local/bin/token\"]");
    }
    for name in env {
        let mut characters = name.chars();
        let valid = characters
            .next()
            .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
            && characters.all(|rest| rest == '_' || rest.is_ascii_alphanumeric());
        if !valid {
            bail!("api_key_command_env lists environment variable names, not values");
        }
    }
    let ttl = match ttl {
        Some(text) => parse_duration(text).context("in api_key_ttl")?,
        None => DEFAULT_CREDENTIAL_TTL,
    };
    Ok(Some(CredentialCommandSpec {
        profile: profile.to_owned(),
        argv: argv.to_vec(),
        env: env.to_vec(),
        ttl,
    }))
}

/// A profile's credential command and the only place its credential goes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandRoute {
    provider: String,
    base_url: String,
    credential: Arc<CommandCredential>,
}

/// The credentials a daemon may send, taken from its own configuration:
/// (provider, endpoint, credential variable) combinations, and the profiles
/// that have a credential command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRoutes {
    routes: BTreeSet<(String, String, String)>,
    /// By profile name. Each holds its credential for the daemon's life, so
    /// every session that uses the profile shares one cached credential.
    commands: BTreeMap<String, CommandRoute>,
}

impl Default for CredentialRoutes {
    /// Only the built-in routes: `OPENAI_API_KEY` to OpenAI's endpoint and
    /// `ANTHROPIC_API_KEY` to Anthropic's.
    fn default() -> Self {
        Self::from_profiles(&BTreeMap::new()).expect("the built-in routes are valid")
    }
}

impl CredentialRoutes {
    /// Fails when a profile's credential command settings are invalid: a
    /// daemon that started without the command would refuse the profile's
    /// sessions later, with a less useful message.
    pub fn from_profiles(profiles: &BTreeMap<String, ConfiguredModel>) -> Result<Self> {
        let mut routes = BTreeSet::new();
        let mut commands = BTreeMap::new();
        for (provider, variable) in BUILTIN_KEY_ENVS {
            routes.insert((
                provider.to_owned(),
                normalize(
                    default_model_base_url(provider).expect("built-in providers have an endpoint"),
                ),
                variable.to_owned(),
            ));
        }
        for (name, profile) in profiles {
            let command = credential_command_spec(
                name,
                profile.api_key_env.as_deref(),
                profile.api_key_command.as_deref(),
                &profile.api_key_command_env,
                profile.api_key_ttl.as_deref(),
            )
            .with_context(|| format!("model profile {name:?}"))?;
            let Some(base_url) = profile
                .base_url
                .as_deref()
                .or_else(|| default_model_base_url(&profile.provider))
            else {
                continue;
            };
            if let Some(command) = command {
                commands.insert(
                    name.clone(),
                    CommandRoute {
                        provider: profile.provider.clone(),
                        base_url: normalize(base_url),
                        credential: Arc::new(CommandCredential::new(command)),
                    },
                );
            }
            if let Some(variable) = &profile.api_key_env {
                routes.insert((
                    profile.provider.clone(),
                    normalize(base_url),
                    variable.clone(),
                ));
            }
        }
        Ok(Self { routes, commands })
    }

    /// The credential variables the configured profiles name.
    pub fn variables(&self) -> impl Iterator<Item = &str> {
        self.routes.iter().map(|(_, _, variable)| variable.as_str())
    }

    /// Refuse a binding that would send a credential this configuration
    /// does not route to that endpoint. Keyless bindings always pass.
    ///
    /// The error names neither the variable nor its value, nor a command,
    /// so a client cannot use it to learn what the daemon has.
    pub fn check(&self, binding: &ModelBinding) -> Result<()> {
        if binding.api_key_command {
            if binding.api_key_env.is_some() {
                bail!("a model binding has either a credential variable or a credential command");
            }
            if self.command_route(binding).is_some() {
                return Ok(());
            }
            bail!(
                "this session host has no model profile of that name with a credential command \
for {}; add api_key_command to a [models.NAME] profile with this name, provider and base_url in \
the session host's configuration",
                binding.base_url
            )
        }
        let Some(variable) = &binding.api_key_env else {
            return Ok(());
        };
        let route = (
            binding.provider.clone(),
            normalize(&binding.base_url),
            variable.clone(),
        );
        if self.routes.contains(&route) {
            return Ok(());
        }
        bail!(
            "this session host has no model profile that sends that credential to {}; add a \
[models.NAME] profile with this provider, base_url, and api_key_env to the session host's \
configuration",
            binding.base_url
        )
    }

    /// The credential command for a binding that asks for one, when this
    /// configuration has it for the binding's profile, provider and
    /// endpoint.
    pub fn command(&self, binding: &ModelBinding) -> Option<Arc<CommandCredential>> {
        self.command_route(binding)
            .map(|route| Arc::clone(&route.credential))
    }

    fn command_route(&self, binding: &ModelBinding) -> Option<&CommandRoute> {
        if !binding.api_key_command {
            return None;
        }
        self.commands
            .get(binding.profile_name.as_deref()?)
            .filter(|route| {
                route.provider == binding.provider && route.base_url == normalize(&binding.base_url)
            })
    }
}

fn normalize(base_url: &str) -> String {
    base_url.trim_end_matches('/').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M-14: a configuration error says where and what, and shows nothing
    /// from the file.
    #[test]
    fn m14_a_configuration_error_does_not_quote_the_file() {
        const TOKEN: &str = "s.bootstrap-TOKEN";
        let cases = [
            // The list is not closed.
            (
                format!("[models.m]\napi_key_command = [\"vault\", \"{TOKEN}\"\n"),
                "line ",
            ),
            // A string where a list belongs: serde names it by its value.
            (
                format!("[models.m]\nprovider = \"openai\"\napi_key_command = \"vault {TOKEN}\"\n"),
                "line 3, column 19: invalid type: a string, expected a sequence",
            ),
            // The same with a quote and a backslash inside the value.
            (
                format!(
                    "[models.m]\nprovider = \"openai\"\napi_key_command = \"a\\\"b\\\\ {TOKEN}\"\n"
                ),
                "invalid type: a string, expected a sequence",
            ),
            (
                format!("[models.m]\napi_key_command = [\"vault\", \"{TOKEN}\"]\n"),
                "missing field `provider`",
            ),
        ];
        for (source, expected) in cases {
            let error =
                parse_config_toml::<BTreeMap<String, BTreeMap<String, ConfiguredModel>>>(&source)
                    .expect_err(&source);
            let text = format!("{error:#}");
            assert!(!text.contains("TOKEN"), "{text}");
            assert!(!text.contains("vault"), "{text}");
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn m14_string_values_are_removed_from_a_message() {
        for (message, expected) in [
            ("plain", "plain"),
            (
                r#"invalid type: string "a \"b\" c", expected x"#,
                "invalid type: a string, expected x",
            ),
            (r#"string "one" and string "two""#, "a string and a string"),
            (r#"string "never closed"#, "a string"),
        ] {
            assert_eq!(without_string_values(message), expected);
        }
    }

    fn binding(provider: &str, base_url: &str, api_key_env: Option<&str>) -> ModelBinding {
        ModelBinding {
            profile_name: None,
            provider: provider.into(),
            model: "m".into(),
            base_url: base_url.into(),
            api_key_env: api_key_env.map(str::to_owned),
            api_key_command: false,
            max_history_bytes: None,
            context_tokens: None,
            reserve_output_tokens: None,
            vision: false,
            max_images: None,
            anthropic: Default::default(),
            openai: Default::default(),
            think: None,
            subagents: None,
        }
    }

    fn routes() -> CredentialRoutes {
        let profiles = toml::from_str::<BTreeMap<String, ConfiguredModel>>(
            r#"
            [router]
            provider = "openai"
            model = "some/model"
            base_url = "https://openrouter.ai/api/v1"
            api_key_env = "OPENROUTER_API_KEY"
            vision = true

            [default-endpoint]
            provider = "openai"
            model = "gpt"
            api_key_env = "WORK_OPENAI_KEY"

            [local]
            provider = "ollama"
            model = "qwen3:8b"

            [gateway]
            provider = "anthropic"
            model = "claude"
            base_url = "https://gateway.example/anthropic"
            api_key_command = ["/usr/local/bin/gateway-token", "--secret-flag"]
            api_key_ttl = "10m"
            "#,
        )
        .unwrap();
        CredentialRoutes::from_profiles(&profiles).unwrap()
    }

    #[test]
    fn f23_a_binding_naming_an_arbitrary_variable_is_refused() {
        let routes = routes();
        for refused in [
            // A variable no profile names.
            binding(
                "openai",
                "https://openrouter.ai/api/v1",
                Some("GITHUB_TOKEN"),
            ),
            // A configured variable, but to another endpoint.
            binding(
                "openai",
                "https://attacker.example/v1",
                Some("OPENROUTER_API_KEY"),
            ),
            // The built-in variable away from OpenAI's endpoint.
            binding("openai", "https://attacker.example", Some("OPENAI_API_KEY")),
            // A configured pair under another provider.
            binding(
                "ollama",
                "https://openrouter.ai/api/v1",
                Some("OPENROUTER_API_KEY"),
            ),
        ] {
            let error = routes.check(&refused).unwrap_err().to_string();
            let variable = refused.api_key_env.as_deref().unwrap();
            assert!(!error.contains(variable), "names the variable: {error}");
        }
    }

    #[test]
    fn f23_configured_and_keyless_bindings_are_accepted() {
        let routes = routes();
        for accepted in [
            binding(
                "openai",
                "https://openrouter.ai/api/v1/",
                Some("OPENROUTER_API_KEY"),
            ),
            binding("openai", "https://api.openai.com", Some("WORK_OPENAI_KEY")),
            binding("openai", "https://api.openai.com/", Some("OPENAI_API_KEY")),
            binding(
                "anthropic",
                "https://api.anthropic.com",
                Some("ANTHROPIC_API_KEY"),
            ),
            // No credential: any endpoint.
            binding("ollama", "http://gpu-box.lan:11434", None),
            binding("openai", "http://127.0.0.1:8080/v1", None),
        ] {
            routes.check(&accepted).unwrap();
        }
        assert_eq!(
            routes.variables().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "ANTHROPIC_API_KEY",
                "OPENAI_API_KEY",
                "OPENROUTER_API_KEY",
                "WORK_OPENAI_KEY"
            ])
        );
    }

    fn command_binding(profile: Option<&str>, provider: &str, base_url: &str) -> ModelBinding {
        ModelBinding {
            profile_name: profile.map(str::to_owned),
            api_key_command: true,
            ..binding(provider, base_url, None)
        }
    }

    #[test]
    fn a_credential_command_runs_only_for_its_own_profile_and_endpoint() {
        let routes = routes();
        let accepted = command_binding(
            Some("gateway"),
            "anthropic",
            "https://gateway.example/anthropic/",
        );
        routes.check(&accepted).unwrap();
        assert_eq!(routes.command(&accepted).unwrap().profile(), "gateway");

        for refused in [
            // The right profile, another endpoint.
            command_binding(Some("gateway"), "anthropic", "https://attacker.example"),
            // The right profile and endpoint, another provider.
            command_binding(
                Some("gateway"),
                "openai",
                "https://gateway.example/anthropic",
            ),
            // A profile the daemon does not have, or one without a command.
            command_binding(
                Some("other"),
                "anthropic",
                "https://gateway.example/anthropic",
            ),
            command_binding(Some("router"), "openai", "https://openrouter.ai/api/v1"),
            // No profile at all.
            command_binding(None, "anthropic", "https://gateway.example/anthropic"),
            // A command and a variable together.
            ModelBinding {
                api_key_env: Some("OPENROUTER_API_KEY".into()),
                ..command_binding(
                    Some("gateway"),
                    "anthropic",
                    "https://gateway.example/anthropic",
                )
            },
        ] {
            let error = routes.check(&refused).unwrap_err().to_string();
            assert!(
                !error.contains("gateway-token"),
                "shows the command: {error}"
            );
            assert!(!error.contains("secret-flag"), "shows the command: {error}");
            assert!(routes.command(&refused).is_none() || refused.api_key_env.is_some());
        }
        // A binding that does not ask for the command never gets it.
        let plain = ModelBinding {
            api_key_command: false,
            ..accepted
        };
        assert!(routes.command(&plain).is_none());
        // Nothing printable shows the argv.
        assert!(!format!("{routes:?}").contains("gateway-token"));
    }

    #[test]
    fn credential_command_settings_are_validated() {
        let argv = vec!["/opt/secret-helper".to_owned()];
        let spec = credential_command_spec("p", None, Some(&argv), &["BOOT".into()], Some("90s"))
            .unwrap()
            .unwrap();
        assert_eq!(spec.ttl, std::time::Duration::from_secs(90));
        assert_eq!(
            credential_command_spec("p", None, Some(&argv), &[], None)
                .unwrap()
                .unwrap()
                .ttl,
            DEFAULT_CREDENTIAL_TTL
        );
        assert!(
            credential_command_spec("p", Some("KEY"), None, &[], None)
                .unwrap()
                .is_none()
        );
        for (key_env, argv, env, ttl) in [
            (Some("KEY"), Some(argv.clone()), vec![], None),
            (None, Some(Vec::new()), vec![], None),
            (None, Some(vec![String::new()]), vec![], None),
            (
                None,
                Some(argv.clone()),
                vec!["sk-secret value".to_owned()],
                None,
            ),
            (None, Some(argv.clone()), vec![], Some("soon")),
            (None, None, vec!["BOOT".to_owned()], None),
            (None, None, vec![], Some("5m")),
        ] {
            let error =
                credential_command_spec("p", key_env, argv.as_deref(), &env, ttl).unwrap_err();
            let text = format!("{error:#}");
            assert!(
                !text.contains("/opt/secret-helper") && !text.contains("sk-secret"),
                "{text}"
            );
        }
    }
}
