//! Skills on a session host (docs/signed-skills.md §4 and §5): the
//! operator's configuration, and the requests that manage the store.
//!
//! Skill management is local only. The requests are refused over the SSH
//! proxy, and like every request they need the control token and come from
//! a process the daemon did not start, so nothing an agent runs can install
//! or remove a skill.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use xshell_skills::{RevokedKeys, SkillStore, Trust, TrustedSigners};

use crate::{ClientRequest, ServerResponse};
use xshell_platform::LockExt;

/// `[session_fabric.skills]`. Off by default: a daemon has no skills until
/// its operator turns the feature on, names trusted signers, and installs
/// each skill.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    pub enabled: bool,
    /// Who may sign skills, and with which key: OpenSSH `allowed_signers`
    /// format (the subset docs/signed-skills.md §4.2 describes).
    pub allowed_signers: Option<PathBuf>,
    /// Keys that are no longer trusted: one public key or `SHA256:`
    /// fingerprint per line.
    pub revoked_keys: Option<PathBuf>,
    /// Whether a skill with scripts may be used in a session whose shell is
    /// not contained (§7). Its scripts then run with the shell's full
    /// authority.
    pub allow_scripts_uncontained: bool,
    /// Where installed skills are kept. Defaults to `skills` in the
    /// session state directory.
    pub store: Option<PathBuf>,
}

impl SkillsConfig {
    pub fn validate(&self) -> Result<()> {
        if self.enabled && self.allowed_signers.is_none() {
            bail!(
                "session_fabric.skills is enabled but names no allowed_signers file: skills are \
                 only usable when signed by someone the operator trusts"
            );
        }
        Ok(())
    }

    /// The operator's skill files, which agent tools may never read: the
    /// trust files, and a store outside the state directory.
    pub fn protected_paths(&self) -> Vec<PathBuf> {
        [&self.allowed_signers, &self.revoked_keys, &self.store]
            .into_iter()
            .flatten()
            .map(|path| expand_home(path))
            .collect()
    }

    pub fn store_directory(&self, state_directory: &Path) -> PathBuf {
        self.store
            .as_deref()
            .map_or_else(|| state_directory.join("skills"), expand_home)
    }
}

/// The trust files, read afresh for each decision so an edit (a new signer,
/// a revoked key) takes effect without a restart.
pub struct LoadedTrust {
    signers: TrustedSigners,
    revoked: RevokedKeys,
}

impl LoadedTrust {
    pub fn get(&self) -> Trust<'_> {
        Trust {
            signers: &self.signers,
            revoked: &self.revoked,
            now: SystemTime::now(),
        }
    }
}

/// A daemon's skills: its store and trust files.
#[derive(Debug)]
pub struct DaemonSkills {
    store: SkillStore,
    allowed_signers: PathBuf,
    revoked_keys: Option<PathBuf>,
    allow_scripts_uncontained: bool,
    /// Held while the store changes, so two installs cannot interleave.
    changes: Mutex<()>,
}

impl DaemonSkills {
    /// The skills a daemon with this configuration has, or `None` when they
    /// are off. The trust files must be readable now, so a typo is found at
    /// startup rather than at the first install.
    pub fn open(config: &SkillsConfig, state_directory: &Path) -> Result<Option<Arc<Self>>> {
        if !config.enabled {
            return Ok(None);
        }
        config.validate()?;
        let allowed_signers = expand_home(
            config
                .allowed_signers
                .as_deref()
                .expect("validated: enabled skills name allowed_signers"),
        );
        let directory = config.store_directory(state_directory);
        let skills = Self {
            store: SkillStore::open(&directory)
                .with_context(|| format!("cannot open the skill store {}", directory.display()))?,
            allowed_signers,
            revoked_keys: config.revoked_keys.as_deref().map(expand_home),
            allow_scripts_uncontained: config.allow_scripts_uncontained,
            changes: Mutex::new(()),
        };
        skills.trust()?;
        Ok(Some(Arc::new(skills)))
    }

    pub fn store(&self) -> &SkillStore {
        &self.store
    }

    pub fn allow_scripts_uncontained(&self) -> bool {
        self.allow_scripts_uncontained
    }

    pub fn trust(&self) -> Result<LoadedTrust> {
        let signers = TrustedSigners::load(&self.allowed_signers).with_context(|| {
            format!(
                "cannot use the trusted skill signers in {}",
                self.allowed_signers.display()
            )
        })?;
        let revoked = match &self.revoked_keys {
            Some(path) => RevokedKeys::load(path).with_context(|| {
                format!("cannot use the revoked skill keys in {}", path.display())
            })?,
            None => RevokedKeys::default(),
        };
        Ok(LoadedTrust { signers, revoked })
    }

    /// The startup line, and a warning for each installed version that no
    /// longer verifies (a revoked signer, a changed file).
    pub fn startup_report(&self) -> (String, Vec<String>) {
        let checked = self
            .trust()
            .and_then(|trust| Ok(self.store.verify(None, trust.get())?));
        match checked {
            Err(error) => (
                format!("on, store {}", self.store.root().display()),
                vec![format!("{error:#}")],
            ),
            Ok(checked) => {
                let current = checked.iter().filter(|each| each.current).count();
                let warnings = checked
                    .iter()
                    .filter_map(|each| {
                        each.problem.as_ref().map(|problem| {
                            format!(
                                "skill {} ({}) cannot be used: {problem}",
                                each.name,
                                &each.manifest_sha256[..12]
                            )
                        })
                    })
                    .collect();
                (
                    format!(
                        "on, {current} installed in {}{}",
                        self.store.root().display(),
                        if self.allow_scripts_uncontained {
                            "; scripts allowed uncontained"
                        } else {
                            ""
                        }
                    ),
                    warnings,
                )
            }
        }
    }

    /// Answer a skill-management request.
    pub fn handle(&self, request: ClientRequest) -> Result<ServerResponse> {
        // Removal needs no trust, so a broken trust file cannot stop the
        // operator removing a skill.
        if let ClientRequest::SkillRemove { name, version } = request {
            let _changes = self.changes.lock_recover();
            let removed = self.store.remove(&name, version.as_deref())?;
            return Ok(ServerResponse::SkillRemoved { name, removed });
        }
        let trust = self.trust()?;
        let trust = trust.get();
        Ok(match request {
            ClientRequest::SkillInspect { path } => ServerResponse::SkillCandidate {
                candidate: self.store.inspect(&require_absolute(&path)?, trust)?,
            },
            ClientRequest::SkillInstall {
                path,
                expected,
                replace_signer,
            } => {
                let path = require_absolute(&path)?;
                let _changes = self.changes.lock_recover();
                ServerResponse::SkillInstalled {
                    skill: self
                        .store
                        .install(&path, trust, expected.as_deref(), replace_signer)?,
                }
            }
            ClientRequest::SkillList => ServerResponse::SkillList {
                skills: self.store.list(trust)?,
            },
            ClientRequest::SkillVerify { name } => ServerResponse::SkillVerified {
                skills: self.store.verify(name.as_deref(), trust)?,
            },
            other => bail!("not a skill request: {other:?}"),
        })
    }
}

/// `~/…` in the operator's configuration is the home directory.
fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => path.to_path_buf(),
    }
}

/// The daemon resolves no relative path for a client: which directory it
/// is relative to is the client's to say.
fn require_absolute(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!(
            "the skill directory must be given as an absolute path, not {}",
            path.display()
        );
    }
    Ok(path.to_path_buf())
}

impl ClientRequest {
    /// Whether this request manages the skill store.
    pub fn is_skill_management(&self) -> bool {
        matches!(
            self,
            Self::SkillInspect { .. }
                | Self::SkillInstall { .. }
                | Self::SkillList
                | Self::SkillVerify { .. }
                | Self::SkillRemove { .. }
        )
    }
}
