//! A provider credential obtained by running a command (`api_key_command`).
//!
//! Gateways that issue short-lived tokens cannot be served by a variable read
//! once at startup. A profile may instead name a command whose standard
//! output is the credential. The command is the session host's own: it comes
//! only from that host's configuration, never from a client, and runs outside
//! every approval and sandbox that applies to the agent's commands.
//!
//! - **Process.** The argv is run directly, never through a shell. Its
//!   environment is the agent allowlist ([`crate::AGENT_ENVIRONMENT_ALLOWLIST`])
//!   plus the variables the profile lists in `api_key_command_env`. Standard
//!   input and standard error are null.
//! - **Limits.** [`COMMAND_TIMEOUT`] of wall time and [`MAX_OUTPUT_BYTES`] of
//!   output.
//! - **Cache.** The credential is kept in memory for the profile's lifetime
//!   (`api_key_ttl`), then the command runs again. It also runs again, once
//!   per request, when the endpoint rejects the credential.
//! - **Secrecy.** No error names the argv or includes the command's output,
//!   and the type's `Debug` shows neither. The variables the profile lists
//!   are registered with [`crate::protect_credential_variable`], so no shell
//!   xshell starts receives them.

use crate::environment::apply_agent_environment;
use async_trait::async_trait;
use std::fmt;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use xshell_adapters::{CredentialRefreshed, CredentialSource, IssuedCredential, RefreshReason};
use xshell_core::AdapterError;

/// How long a credential is used before the command runs again, unless the
/// profile sets `api_key_ttl`.
pub const DEFAULT_CREDENTIAL_TTL: Duration = Duration::from_secs(5 * 60);
/// Wall time allowed for one run of a credential command.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// The most a credential command may print.
pub const MAX_OUTPUT_BYTES: usize = 16 * 1024;

/// A profile's credential command, as configured.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialCommandSpec {
    /// The `[models.NAME]` profile the command belongs to.
    pub profile: String,
    /// The program and its arguments. Not empty.
    pub argv: Vec<String>,
    /// Variables of this process's environment the command also receives.
    pub env: Vec<String>,
    /// How long a credential is used before the command runs again.
    pub ttl: Duration,
}

// The argv can hold a secret (a bootstrap token passed as an argument), so
// it is not shown.
impl fmt::Debug for CredentialCommandSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialCommandSpec")
            .field("profile", &self.profile)
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

/// A credential command and the credential it last produced.
///
/// Share one per profile for the life of the process: the cache is what
/// keeps the command from running on every request.
pub struct CommandCredential {
    spec: CredentialCommandSpec,
    timeout: Duration,
    cache: Mutex<Option<Cached>>,
}

struct Cached {
    value: String,
    obtained: Instant,
}

impl fmt::Debug for CommandCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommandCredential")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

/// Two are equal when they are configured alike, whatever they have cached.
impl PartialEq for CommandCredential {
    fn eq(&self, other: &Self) -> bool {
        self.spec == other.spec
    }
}

impl Eq for CommandCredential {}

impl CommandCredential {
    pub fn new(spec: CredentialCommandSpec) -> Self {
        for variable in &spec.env {
            crate::protect_credential_variable(variable);
        }
        Self {
            spec,
            timeout: COMMAND_TIMEOUT,
            cache: Mutex::new(None),
        }
    }

    pub fn profile(&self) -> &str {
        &self.spec.profile
    }

    fn failure(&self, what: impl fmt::Display) -> AdapterError {
        AdapterError::Credential(format!(
            "the credential command of model profile {:?} {what}",
            self.spec.profile
        ))
    }

    fn issued(&self, value: String, reason: RefreshReason) -> IssuedCredential {
        IssuedCredential {
            value,
            refreshed: Some(CredentialRefreshed {
                profile: self.spec.profile.clone(),
                reason,
            }),
        }
    }

    /// Run the command once and return the credential it printed.
    async fn run(&self) -> Result<String, AdapterError> {
        let Some((program, arguments)) = self.spec.argv.split_first() else {
            return Err(self.failure("is empty"));
        };
        let mut command = Command::new(program);
        command.args(arguments);
        apply_agent_environment(&mut command);
        for name in &self.spec.env {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // Recorded as a child this code waits on, so the daemon's orphan
        // reaper (Linux) cannot take its exit status first (M-21).
        let mut child =
            xshell_platform::children::spawn_waited(|| command.spawn(), tokio::process::Child::id)
                .map_err(|error| self.failure(format!("could not be started: {}", error.kind())))?;
        let mut stdout = child.stdout.take().expect("stdout was piped");
        let finished = tokio::time::timeout(self.timeout, async {
            let mut output = Vec::new();
            (&mut stdout)
                .take(MAX_OUTPUT_BYTES as u64 + 1)
                .read_to_end(&mut output)
                .await?;
            if output.len() > MAX_OUTPUT_BYTES {
                return Ok(None);
            }
            let status = child.wait().await?;
            Ok::<_, std::io::Error>(Some((output, status)))
        })
        .await;
        let (output, status) = match finished {
            Err(_) => {
                return Err(self.failure(format!(
                    "did not finish within {} s",
                    self.timeout.as_secs_f32()
                )));
            }
            Ok(Err(error)) => {
                return Err(self.failure(format!("could not be read: {}", error.kind())));
            }
            Ok(Ok(None)) => {
                return Err(
                    self.failure(format!("printed more than {} KiB", MAX_OUTPUT_BYTES / 1024))
                );
            }
            Ok(Ok(Some(finished))) => finished,
        };
        if !status.success() {
            return Err(self.failure(match status.code() {
                Some(code) => format!("failed with exit status {code}"),
                None => "was ended by a signal".to_owned(),
            }));
        }
        let value = String::from_utf8(output)
            .map_err(|_| self.failure("printed bytes that are not text"))?;
        let value = value.trim();
        if value.is_empty() {
            return Err(self.failure("printed nothing"));
        }
        if value.chars().any(char::is_control) {
            return Err(self.failure("printed more than one line, or control characters"));
        }
        Ok(value.to_owned())
    }
}

#[async_trait]
impl CredentialSource for CommandCredential {
    async fn current(&self) -> Result<IssuedCredential, AdapterError> {
        // Held across the run, so requests that arrive together wait for
        // one run and share its result.
        let mut cache = self.cache.lock().await;
        let reason = match &*cache {
            Some(cached) if cached.obtained.elapsed() < self.spec.ttl => {
                return Ok(IssuedCredential {
                    value: cached.value.clone(),
                    refreshed: None,
                });
            }
            Some(_) => RefreshReason::Expired,
            None => RefreshReason::Initial,
        };
        let value = self.run().await?;
        *cache = Some(Cached {
            value: value.clone(),
            obtained: Instant::now(),
        });
        Ok(self.issued(value, reason))
    }

    async fn after_rejection(
        &self,
        rejected: &str,
    ) -> Result<Option<IssuedCredential>, AdapterError> {
        let mut cache = self.cache.lock().await;
        // Another request already replaced the rejected credential.
        if let Some(cached) = &*cache
            && cached.value != rejected
        {
            return Ok(Some(IssuedCredential {
                value: cached.value.clone(),
                refreshed: None,
            }));
        }
        let value = self.run().await?;
        // The command has nothing newer: the rejection is the answer.
        if value == rejected {
            return Ok(None);
        }
        *cache = Some(Cached {
            value: value.clone(),
            obtained: Instant::now(),
        });
        Ok(Some(self.issued(value, RefreshReason::Rejected)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn spec(script: &str, ttl: Duration) -> CredentialCommandSpec {
        CredentialCommandSpec {
            profile: "gateway".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: Vec::new(),
            ttl,
        }
    }

    /// A command that prints `token-N`, where N counts its runs in `counter`.
    fn counting(counter: &Path) -> String {
        format!(
            "n=$(cat {0} 2>/dev/null || echo 0); n=$((n + 1)); echo $n > {0}; echo token-$n",
            counter.display()
        )
    }

    fn message(error: AdapterError) -> String {
        match error {
            AdapterError::Credential(_) => error.to_string(),
            other => panic!("expected a credential error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_credential_is_cached_until_it_expires() {
        let directory = tempfile::tempdir().unwrap();
        let counter = directory.path().join("runs");
        let cached = CommandCredential::new(spec(&counting(&counter), Duration::from_secs(3600)));
        let first = cached.current().await.unwrap();
        assert_eq!(first.value, "token-1");
        assert_eq!(
            first.refreshed,
            Some(CredentialRefreshed {
                profile: "gateway".into(),
                reason: RefreshReason::Initial
            })
        );
        let second = cached.current().await.unwrap();
        assert_eq!(second.value, "token-1");
        assert_eq!(second.refreshed, None);

        // A lifetime of zero expires at once.
        let expiring = CommandCredential::new(spec(&counting(&counter), Duration::ZERO));
        assert_eq!(expiring.current().await.unwrap().value, "token-2");
        let again = expiring.current().await.unwrap();
        assert_eq!(again.value, "token-3");
        assert_eq!(again.refreshed.unwrap().reason, RefreshReason::Expired);
    }

    #[tokio::test]
    async fn a_rejected_credential_is_replaced_once() {
        let directory = tempfile::tempdir().unwrap();
        let counter = directory.path().join("runs");
        let source = CommandCredential::new(spec(&counting(&counter), Duration::from_secs(3600)));
        assert_eq!(source.current().await.unwrap().value, "token-1");
        let next = source.after_rejection("token-1").await.unwrap().unwrap();
        assert_eq!(next.value, "token-2");
        assert_eq!(next.refreshed.unwrap().reason, RefreshReason::Rejected);
        // A request that was sent with the old credential gets the new one
        // without another run.
        let shared = source.after_rejection("token-1").await.unwrap().unwrap();
        assert_eq!(shared.value, "token-2");
        assert_eq!(shared.refreshed, None);
        assert_eq!(std::fs::read_to_string(&counter).unwrap().trim(), "2");
        assert_eq!(source.current().await.unwrap().value, "token-2");
    }

    #[tokio::test]
    async fn a_command_with_nothing_newer_leaves_the_rejection_standing() {
        let source = CommandCredential::new(spec("echo same", Duration::from_secs(3600)));
        assert_eq!(source.current().await.unwrap().value, "same");
        assert!(source.after_rejection("same").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn failures_never_show_the_output_or_the_argv() {
        let failing = CommandCredential::new(spec("echo hunter2; exit 3", DEFAULT_CREDENTIAL_TTL));
        let text = message(failing.current().await.err().unwrap());
        assert!(text.contains("exit status 3"), "{text}");
        assert!(text.contains("\"gateway\""), "{text}");
        assert!(
            !text.contains("hunter2") && !text.contains("/bin/sh"),
            "{text}"
        );
        assert!(!format!("{failing:?}").contains("hunter2"));

        for (script, expected) in [
            ("true", "printed nothing"),
            ("echo one; echo two", "more than one line"),
            (
                "head -c 20000 /dev/zero | tr '\\0' a",
                "printed more than 16 KiB",
            ),
            ("printf '\\377\\376'", "not text"),
            ("kill -9 $$", "ended by a signal"),
        ] {
            let source = CommandCredential::new(spec(script, DEFAULT_CREDENTIAL_TTL));
            let text = message(source.current().await.err().unwrap());
            assert!(text.contains(expected), "{script}: {text}");
        }

        let missing = CommandCredential::new(CredentialCommandSpec {
            argv: vec!["/nonexistent/xshell-credential-helper".into()],
            ..spec("", DEFAULT_CREDENTIAL_TTL)
        });
        let text = message(missing.current().await.err().unwrap());
        assert!(text.contains("could not be started"), "{text}");
        assert!(!text.contains("xshell-credential-helper"), "{text}");
    }

    #[tokio::test]
    async fn a_command_that_hangs_is_stopped() {
        let mut source = CommandCredential::new(spec("sleep 30", DEFAULT_CREDENTIAL_TTL));
        source.timeout = Duration::from_millis(200);
        let started = Instant::now();
        let text = message(source.current().await.err().unwrap());
        assert!(text.contains("did not finish"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(10));
        // The failure is not cached: the next request runs the command again.
        assert!(source.cache.lock().await.is_none());
    }

    #[test]
    fn the_command_sees_only_the_allowlist_and_the_variables_it_is_given() {
        const CHILD: &str = "XSHELL_P4_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let script =
                "echo \"${XSHELL_P4_GIVEN:-unset}:${XSHELL_P4_OTHER:-unset}:${HOME:+home}\"";
            let source = CommandCredential::new(CredentialCommandSpec {
                env: vec!["XSHELL_P4_GIVEN".into()],
                ..spec(script, DEFAULT_CREDENTIAL_TTL)
            });
            let value = runtime.block_on(source.current()).unwrap().value;
            assert_eq!(value, "given:unset:home");
            return;
        }
        // The environment is process-wide, so the probe runs in a child.
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "credential_command::tests::the_command_sees_only_the_allowlist_and_the_variables_it_is_given",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XSHELL_P4_GIVEN", "given")
            .env("XSHELL_P4_OTHER", "other")
            .env("HOME", "/home/u")
            .status()
            .unwrap();
        assert!(status.success(), "the probe failed: {status}");
    }
}
