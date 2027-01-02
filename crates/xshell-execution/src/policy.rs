//! Approval policies: which tool calls run, which need a human decision,
//! and which are refused, combined with the approval mode.
//!
//! A policy has three optional lists. Each entry names a tool (`read_file`),
//! `run_shell` with a pattern matched against the command's parsed argument
//! vector (`run_shell: yapcad export *`), or a read-only tool with a path
//! pattern matched against the canonical path of the object it opens
//! (`read_file: config/.env`; denials ignore letter case, allows do not). A
//! call is decided by the first rule of this table that matches:
//!
//! | The call | `off` | `ask` | `auto` |
//! |---|---|---|---|
//! | matches `denied` | deny | deny | deny |
//! | matches no list while an `allowed` list exists | deny | deny | deny |
//! | matches `always_allowed` | deny | run | run |
//! | matches `allowed` | deny | prompt | run |
//! | is unlisted, with no `allowed` list | default | default | default |
//!
//! The default is the behaviour without a policy: read-only calls on
//! non-sensitive paths run, and gated calls are denied, prompted, or run by
//! mode. In `off`, a call that can change anything (a shell command, or a
//! read-write provided tool) is denied even when it is not gated. A path in a `prompt` sensitivity class stays gated even when an
//! entry always allows its tool, unless the session host's own policy names
//! the path.
//!
//! The session host's policy is the base. A client may add an overlay; each
//! policy decides the call and the stricter decision wins, so an overlay can
//! only restrict. An overlay is silent about calls it does not list.
//!
//! Allow patterns match one simple command as written (no pipeline, `;`,
//! `&&`, redirection, substitution or brace expansion; a plain command word
//! compared literally). `*` inside an allow word does not match `/`, and an
//! allow never matches an argument with a `..` component or an unquoted glob
//! or tilde (F19). Only a bare `run_shell` entry matches compound commands.
//!
//! Deny patterns are checked against every program a command would run, as
//! [`crate::shell_policy`] reads it: split with the shell's quoting rules,
//! command words resolved through the working directory, `PATH` and
//! symlinks, compared by folded name and by file identity, with transparent
//! wrappers (`command`, `exec`, `nohup`, `time -p`, plain `env`) seen
//! through. When a policy has shell deny patterns and a command cannot be
//! fully checked (a substitution, a shell or inline interpreter, a wrapper
//! such as `sudo` or `xargs`, a compound command that binds names or writes
//! files before a later part runs), it is never run unattended: it is
//! prompted in `ask` mode and denied otherwise. A deny list still cannot see
//! what an allowed program does internally (H6), and the list of programs
//! that run other programs cannot be complete, so a shell denial guards
//! against mistakes and does not hold against a model working around it.

use crate::shell_policy::{self, Lookup, plain_command_word};
use crate::{ApprovalPolicy, SensitivePaths};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::Path;

/// A policy as written in configuration or sent by a client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyConfig {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub always_allowed: Vec<String>,
    /// When present, calls outside `always_allowed` and this list are
    /// denied, even if the list is empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub denied: Vec<String>,
    /// Calls put to a person whatever the approval mode allows, `auto`
    /// included. Matched as `denied` entries are, so a command cannot dodge
    /// one by how it is spelled. Last, and omitted when empty, so a policy
    /// without it keeps the identity it had before the list existed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub always_ask: Vec<String>,
}

impl PolicyConfig {
    pub fn is_empty(&self) -> bool {
        self.always_allowed.is_empty()
            && self.allowed.is_none()
            && self.denied.is_empty()
            && self.always_ask.is_empty()
    }
}

/// What a policy decides for one call. Ordered from strictest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PolicyDecision {
    Deny,
    Prompt,
    Run,
}

/// The facts about a call that its decision depends on.
#[derive(Debug, Clone, Copy)]
pub struct CallFacts<'a> {
    pub tool: &'a str,
    /// The `run_shell` command, when the call is one.
    pub command: Option<&'a str>,
    /// The canonical path a read-only tool opened, when preparation
    /// succeeded.
    pub path: Option<&'a Path>,
    /// Whether the call needs approval without a policy: a shell command, or
    /// a read of a path in a `prompt` sensitivity class.
    pub gated: bool,
    /// Whether the path is in a `prompt` sensitivity class.
    pub sensitive: bool,
    /// Whether the call can change anything: a shell command, or a
    /// provided tool declared read-write. The `off` mode denies these by
    /// default, so `off` keeps meaning the agent changes nothing, even for
    /// a provided tool that needs no approval.
    pub writes: bool,
    /// The working directory a `run_shell` command runs in, so a command
    /// word with `/` can be resolved to the program it runs (F19).
    pub cwd: Option<&'a Path>,
    /// The `PATH` bare command words are looked up in. `None` uses the
    /// process's own `PATH`, which agent shells inherit.
    pub search_path: Option<&'a OsStr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Rule {
    /// Any call to the tool.
    Tool(String),
    /// A simple `run_shell` command whose words match.
    Shell(Vec<String>),
    /// A file tool on a path matching the pattern.
    Path { tool: String, pattern: String },
}

/// The tools a path entry may name.
const PATH_TOOLS: &[&str] = &[
    "read_file",
    "list_directory",
    "view_image",
    "write_file",
    "edit_file",
];

impl Rule {
    fn parse(entry: &str) -> Result<Self> {
        let entry = entry.trim();
        let (tool, argument) = match entry.split_once(':') {
            Some((tool, argument)) => (tool.trim(), Some(argument.trim())),
            None => (entry, None),
        };
        if tool.is_empty() || !tool.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("{entry:?} does not start with a tool name");
        }
        match argument {
            None => Ok(Self::Tool(tool.to_owned())),
            Some("") => bail!("{entry:?} has nothing after the colon"),
            Some(pattern) if tool == "run_shell" => {
                let words = shell_words::split(pattern)
                    .map_err(|error| anyhow::anyhow!("{entry:?}: {error}"))?;
                if words.is_empty() {
                    bail!("{entry:?} has no command pattern");
                }
                Ok(Self::Shell(words))
            }
            Some(pattern) if PATH_TOOLS.contains(&tool) => Ok(Self::Path {
                tool: tool.to_owned(),
                pattern: pattern.to_owned(),
            }),
            Some(_) => bail!(
                "{entry:?}: only run_shell takes a command pattern, and only {} take a path",
                PATH_TOOLS.join(", ")
            ),
        }
    }

    fn tool(&self) -> &str {
        match self {
            Self::Tool(tool) | Self::Path { tool, .. } => tool,
            Self::Shell(_) => "run_shell",
        }
    }

    /// Whether the rule allows (or always allows) this call.
    fn allows(&self, call: &CallFacts) -> bool {
        if self.tool() != call.tool {
            return false;
        }
        match self {
            Self::Tool(_) => true,
            Self::Shell(pattern) => call
                .command
                .is_some_and(|command| allow_matches(pattern, command, call.cwd)),
            // Exact: an allow must not reach a differently cased object.
            Self::Path { pattern, .. } => call
                .path
                .is_some_and(|path| path_matches(pattern, path, false)),
        }
    }

    /// Whether the rule denies this call, or for an `always_ask` entry puts
    /// it to a person. Shell patterns are also checked against each part of
    /// a compound command.
    fn denies(&self, call: &CallFacts) -> bool {
        // `edit_file` reads the file it changes, and its errors ("not found",
        // "occurs N times") tell the agent what the file holds, so a path
        // denied to `read_file` is denied to `edit_file` too.
        let reads_through_edit = matches!(self, Self::Path { tool, .. } if tool == "read_file")
            && call.tool == "edit_file";
        if self.tool() != call.tool && !reads_through_edit {
            return false;
        }
        match self {
            Self::Shell(pattern) => call
                .command
                .is_some_and(|command| deny_matches(pattern, command, &lookup(call))),
            // Case-folded: a denial must not be dodged by spelling (F13).
            Self::Path { pattern, .. } => call
                .path
                .is_some_and(|path| path_matches(pattern, path, true)),
            Self::Tool(_) => true,
        }
    }

    /// Whether a call this rule matches is necessarily also matched by
    /// `other`, for override warnings.
    fn covered_by(&self, other: &Rule) -> bool {
        self == other || matches!(other, Rule::Tool(tool) if tool == self.tool())
    }
}

/// Which of the two policies a decision came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyLayer {
    /// The session host's own policy.
    Base,
    /// The client's overlay, which can only restrict.
    Overlay,
}

impl PolicyLayer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Overlay => "overlay",
        }
    }
}

/// A policy's lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyList {
    Denied,
    AlwaysAllowed,
    Allowed,
    AlwaysAsk,
}

impl PolicyList {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::AlwaysAllowed => "always_allowed",
            Self::Allowed => "allowed",
            Self::AlwaysAsk => "always_ask",
        }
    }
}

/// What settled a call before any person or program was asked: the part of
/// the approval rules whose decision was the effective one. Recorded with
/// every decision so the audit trail says what decided, not only what was
/// decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionBasis {
    /// An entry in one of a policy's lists matched, as written in the
    /// policy. The approval mode still applies: an allowed call is denied in
    /// `off` mode and prompted in `ask` mode, and an `always_ask` call is
    /// denied in `off` mode and prompted in every other.
    Entry {
        layer: PolicyLayer,
        list: PolicyList,
        entry: String,
    },
    /// The policy has an `allowed` list and the call matched none of its
    /// entries.
    NotListed { layer: PolicyLayer },
    /// The policy denies some shell commands by pattern, and this command
    /// could not be read reliably enough to check it, so it is never run
    /// unattended.
    UncheckableCommand { layer: PolicyLayer },
    /// No policy entry matched: the approval mode's behaviour without a
    /// policy.
    ModeDefault,
    /// The tool is not one this agent may use, or does not exist. Refused
    /// before the policy is consulted.
    NotInToolset,
    /// The turn's limits refused the call before the policy was consulted:
    /// too many calls in one response, or the tool-call budget is spent.
    TurnLimit,
    /// The call would read a path in the session host's `block` class.
    /// Refused before the policy is consulted, in every approval mode.
    BlockedPath,
}

impl DecisionBasis {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Entry { .. } => "entry",
            Self::NotListed { .. } => "not_listed",
            Self::UncheckableCommand { .. } => "uncheckable_command",
            Self::ModeDefault => "mode_default",
            Self::NotInToolset => "not_in_toolset",
            Self::TurnLimit => "turn_limit",
            Self::BlockedPath => "blocked_path",
        }
    }

    pub fn layer(&self) -> Option<PolicyLayer> {
        match self {
            Self::Entry { layer, .. }
            | Self::NotListed { layer }
            | Self::UncheckableCommand { layer } => Some(*layer),
            Self::ModeDefault | Self::NotInToolset | Self::TurnLimit | Self::BlockedPath => None,
        }
    }
}

/// A decision and what made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuledDecision {
    pub decision: PolicyDecision,
    pub basis: DecisionBasis,
}

/// One parsed policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    always_allowed: Vec<Rule>,
    allowed: Option<Vec<Rule>>,
    denied: Vec<Rule>,
    always_ask: Vec<Rule>,
    /// The configuration it was parsed from, so decisions can name entries
    /// as written and the audit trail can record the policy itself.
    config: PolicyConfig,
    /// SHA-256 of the canonical encoding of `config`; `None` for an empty
    /// policy, which decides nothing.
    identity: Option<String>,
}

/// The identity of a policy configuration: SHA-256 over its JSON encoding.
/// The encoding is canonical because `PolicyConfig` serializes its fields in
/// declaration order and omits empty lists; entry order is part of the
/// identity, as it is part of what was written.
pub fn policy_identity(config: &PolicyConfig) -> Option<String> {
    use sha2::{Digest, Sha256};
    if config.is_empty() {
        return None;
    }
    let encoded = serde_json::to_vec(config).expect("a policy configuration always serializes");
    Some(hex::encode(Sha256::digest(encoded)))
}

impl Policy {
    /// Parse a policy, returning warnings for allow entries a denial
    /// overrides.
    pub fn parse(config: &PolicyConfig) -> Result<(Self, Vec<String>)> {
        let parse = |entries: &[String]| -> Result<Vec<Rule>> {
            entries.iter().map(|entry| Rule::parse(entry)).collect()
        };
        let policy = Self {
            always_allowed: parse(&config.always_allowed)?,
            allowed: config.allowed.as_deref().map(parse).transpose()?,
            denied: parse(&config.denied)?,
            always_ask: parse(&config.always_ask)?,
            config: config.clone(),
            identity: policy_identity(config),
        };
        let mut warnings = Vec::new();
        let listed = config
            .always_allowed
            .iter()
            .zip(&policy.always_allowed)
            .map(|(entry, rule)| ("always_allowed", entry, rule))
            .chain(
                config
                    .allowed
                    .iter()
                    .flatten()
                    .zip(policy.allowed.iter().flatten())
                    .map(|(entry, rule)| ("allowed", entry, rule)),
            );
        for (list, entry, rule) in listed {
            if let Some((denied, _)) = config
                .denied
                .iter()
                .zip(&policy.denied)
                .find(|(_, denial)| rule.covered_by(denial))
            {
                warnings.push(format!(
                    "{list} entry {entry:?} has no effect: denied entry {denied:?} overrides it"
                ));
            }
        }
        for (entry, rule) in config.always_ask.iter().zip(&policy.always_ask) {
            if let Some((denied, _)) = config
                .denied
                .iter()
                .zip(&policy.denied)
                .find(|(_, denial)| rule.covered_by(denial))
            {
                warnings.push(format!(
                    "always_ask entry {entry:?} has no effect: denied entry {denied:?} overrides it"
                ));
            }
        }
        for (entry, rule) in config.always_allowed.iter().zip(&policy.always_allowed) {
            if let Some((asked, _)) = config
                .always_ask
                .iter()
                .zip(&policy.always_ask)
                .find(|(_, ask)| rule.covered_by(ask))
            {
                warnings.push(format!(
                    "always_allowed entry {entry:?} still asks: always_ask entry {asked:?} \
                     overrides it"
                ));
            }
        }
        Ok((policy, warnings))
    }

    /// SHA-256 of the policy's configuration, or `None` for an empty
    /// policy.
    pub fn identity(&self) -> Option<&str> {
        self.identity.as_deref()
    }

    /// The configuration the policy was parsed from.
    pub fn config(&self) -> &PolicyConfig {
        &self.config
    }

    /// Decide `call` under `mode`. `base` is true for the session host's
    /// policy, which alone may let a named path skip the sensitive-path
    /// prompt, and whose silence means the default behaviour.
    fn decide(&self, call: &CallFacts, mode: ApprovalPolicy, base: bool) -> RuledDecision {
        let layer = if base {
            PolicyLayer::Base
        } else {
            PolicyLayer::Overlay
        };
        let mut ruled = self.decide_by_rules(call, mode, layer);
        if self.is_uncheckable(&self.always_ask, call) {
            // An `always_ask` entry names some shell commands and this one
            // cannot be read reliably enough to know it is not one of them.
            // Fail closed: it is put to a person rather than run.
            let ceiling = if mode == ApprovalPolicy::Off {
                PolicyDecision::Deny
            } else {
                PolicyDecision::Prompt
            };
            if ceiling < ruled.decision {
                ruled = RuledDecision {
                    decision: ceiling,
                    basis: DecisionBasis::UncheckableCommand { layer },
                };
            }
        }
        if self.is_uncheckable(&self.denied, call) {
            // A shell denial exists but this command cannot be read reliably
            // enough to know it does not match. Fail closed: a person may
            // still approve it, but it never runs unattended.
            let ceiling = if mode == ApprovalPolicy::Ask {
                PolicyDecision::Prompt
            } else {
                PolicyDecision::Deny
            };
            if ceiling < ruled.decision {
                return RuledDecision {
                    decision: ceiling,
                    basis: DecisionBasis::UncheckableCommand { layer },
                };
            }
        }
        ruled
    }

    /// The `index`th entry of `list`, as written.
    fn entry(&self, layer: PolicyLayer, list: PolicyList, index: usize) -> DecisionBasis {
        let written = match list {
            PolicyList::Denied => &self.config.denied,
            PolicyList::AlwaysAllowed => &self.config.always_allowed,
            PolicyList::Allowed => self
                .config
                .allowed
                .as_ref()
                .expect("an allowed rule exists"),
            PolicyList::AlwaysAsk => &self.config.always_ask,
        };
        DecisionBasis::Entry {
            layer,
            list,
            entry: written[index].trim().to_owned(),
        }
    }

    /// Whether `rules` (the `denied` or the `always_ask` list) name some
    /// shell commands by pattern and `call` is a shell command those
    /// patterns cannot be checked against reliably.
    fn is_uncheckable(&self, rules: &[Rule], call: &CallFacts) -> bool {
        call.tool == "run_shell"
            && rules.iter().any(|rule| matches!(rule, Rule::Shell(_)))
            && call.command.is_none_or(|command| {
                let lookup = lookup(call);
                match shell_policy::analyze(command, &lookup) {
                    None => true,
                    Some(invocations) => rules.iter().any(|rule| {
                        matches!(rule, Rule::Shell(pattern)
                            if option_displaces_pattern(pattern, &invocations, &lookup))
                    }),
                }
            })
    }

    fn decide_by_rules(
        &self,
        call: &CallFacts,
        mode: ApprovalPolicy,
        layer: PolicyLayer,
    ) -> RuledDecision {
        let base = layer == PolicyLayer::Base;
        let ruled = |decision, basis| RuledDecision { decision, basis };
        if let Some(index) = self.denied.iter().position(|rule| rule.denies(call)) {
            return ruled(
                PolicyDecision::Deny,
                self.entry(layer, PolicyList::Denied, index),
            );
        }
        let always = self
            .always_allowed
            .iter()
            .position(|rule| rule.allows(call));
        let allowed = self
            .allowed
            .as_ref()
            .and_then(|rules| rules.iter().position(|rule| rule.allows(call)));
        if self.allowed.is_some() && always.is_none() && allowed.is_none() {
            return ruled(PolicyDecision::Deny, DecisionBasis::NotListed { layer });
        }
        // A call the policy says to ask about is put to a person in every
        // mode that can ask, whatever an allow entry or `auto` would do.
        if let Some(index) = self.always_ask.iter().position(|rule| rule.denies(call)) {
            let decision = if mode == ApprovalPolicy::Off {
                PolicyDecision::Deny
            } else {
                PolicyDecision::Prompt
            };
            return ruled(decision, self.entry(layer, PolicyList::AlwaysAsk, index));
        }
        let matched = always
            .map(|index| (PolicyList::AlwaysAllowed, index))
            .or(allowed.map(|index| (PolicyList::Allowed, index)));
        if let Some((list, index)) = matched {
            let basis = self.entry(layer, list, index);
            if mode == ApprovalPolicy::Off {
                return ruled(PolicyDecision::Deny, basis);
            }
            let names_path =
                always.is_some_and(|index| matches!(self.always_allowed[index], Rule::Path { .. }));
            let needs_prompt = match always {
                // Always allowed: runs, unless the path is sensitive and
                // only the host's policy naming it may skip that prompt.
                Some(_) => call.sensitive && !(base && names_path),
                None => true,
            };
            let decision = if needs_prompt && mode == ApprovalPolicy::Ask {
                PolicyDecision::Prompt
            } else {
                PolicyDecision::Run
            };
            return ruled(decision, basis);
        }
        if !base {
            // An overlay is silent about calls it does not list.
            return ruled(PolicyDecision::Run, DecisionBasis::ModeDefault);
        }
        ruled(default_decision(call, mode), DecisionBasis::ModeDefault)
    }
}

/// The behaviour without a policy.
pub fn default_decision(call: &CallFacts, mode: ApprovalPolicy) -> PolicyDecision {
    if mode == ApprovalPolicy::Off && call.writes {
        return PolicyDecision::Deny;
    }
    if !call.gated {
        return PolicyDecision::Run;
    }
    match mode {
        ApprovalPolicy::Off => PolicyDecision::Deny,
        ApprovalPolicy::Ask => PolicyDecision::Prompt,
        // A file tool writing a sensitive path (a credential, a shell
        // start-up file, a git hook) is put to a person even in `auto`: the
        // write could run code or plant a key the next time something starts.
        // With nobody to answer, as in a headless run, the prompt is denied.
        ApprovalPolicy::Auto if call.writes && call.sensitive && call.path.is_some() => {
            PolicyDecision::Prompt
        }
        ApprovalPolicy::Auto | ApprovalPolicy::AutoSensitive => PolicyDecision::Run,
    }
}

/// The session host's policy and an optional client overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovalRules {
    pub base: Policy,
    pub overlay: Option<Policy>,
}

impl ApprovalRules {
    /// The decision for `call`: the stricter of the base's and the
    /// overlay's.
    pub fn decide(&self, call: &CallFacts, mode: ApprovalPolicy) -> PolicyDecision {
        self.decide_with_basis(call, mode).decision
    }

    /// The decision for `call` and what made it. When the overlay is
    /// stricter, its basis is reported; otherwise the base's, which also
    /// covers an overlay that says nothing about the call.
    pub fn decide_with_basis(&self, call: &CallFacts, mode: ApprovalPolicy) -> RuledDecision {
        let base = self.base.decide(call, mode, true);
        match &self.overlay {
            Some(overlay) => {
                let overlay = overlay.decide(call, mode, false);
                if overlay.decision < base.decision {
                    overlay
                } else {
                    base
                }
            }
            None => base,
        }
    }
}

/// Where `call`'s command words are looked up.
fn lookup<'a>(call: &CallFacts<'a>) -> Lookup<'a> {
    Lookup {
        cwd: call.cwd,
        search_path: call.search_path,
    }
}

/// Whether an allow pattern matches `command`: a single simple command, with
/// no redirection, whose words match the pattern as written (F19).
///
/// - The command word must be plain and is compared literally: an allow is
///   for the program it names, so `./make` or `MAKE` is not `make`.
/// - `*` inside a pattern word does not match `/`; a pattern word that is
///   exactly `*` matches any one word, and a final `*` any remaining words.
/// - No match is made when any word holds a `..` path component or an
///   unquoted glob or tilde the shell would expand: `cat docs/*` must not
///   allow `cat docs/../../etc/passwd`, and `rm -rf build/*` must not allow
///   `rm -rf build/../..`.
///
/// A pattern word with a directory before its `*`, such as `docs/*`, is a
/// grant for that directory. The argument it matches is resolved through
/// symbolic links, and no match is made when it leads outside the directory
/// (F31). The check is made when the command is decided: a link changed
/// between the decision and the run is not seen.
fn allow_matches(pattern: &[String], command: &str, cwd: Option<&Path>) -> bool {
    let Some(segments) = shell_policy::segments(command) else {
        return false;
    };
    let [segment] = segments.as_slice() else {
        return false;
    };
    // A redirection's file is not among the words the pattern is compared
    // with: `sh < script` is not the `sh` an entry allowed (F34).
    if segment.writes_file
        || segment.reads_file
        || segment
            .words
            .iter()
            .any(|word| word.expands || has_parent_component(&word.text))
    {
        return false;
    }
    let words: Vec<String> = segment.words.iter().map(|word| word.text.clone()).collect();
    let (Some(first), Some(pattern_first)) = (words.first(), pattern.first()) else {
        return false;
    };
    plain_command_word(first)
        && wildcard(pattern_first, first, true)
        && arguments_match(&pattern[1..], &words[1..], true)
        && pattern[1..]
            .iter()
            .zip(&words[1..])
            .all(|(pattern, word)| stays_in_pattern_directory(pattern, word, cwd))
}

/// Whether `word`, an argument matched by `pattern`, still lies in the
/// directory the pattern names once symbolic links are followed. True for a
/// pattern that names no directory before its first `*`.
fn stays_in_pattern_directory(pattern: &str, word: &str, cwd: Option<&Path>) -> bool {
    let Some(star) = pattern.find('*') else {
        return true;
    };
    let Some(slash) = pattern[..star].rfind('/') else {
        return true;
    };
    let directory = Path::new(&pattern[..=slash]);
    let absolute = |path: &Path| {
        if path.is_absolute() {
            Some(path.to_owned())
        } else {
            cwd.map(|cwd| cwd.join(path))
        }
    };
    // Without a working directory a relative path cannot be resolved, so
    // there is nothing to compare.
    let (Some(directory), Some(target)) = (absolute(directory), absolute(Path::new(word))) else {
        return true;
    };
    resolve_existing(&target).starts_with(resolve_existing(&directory))
}

/// `path` with symbolic links followed as far as it exists: the longest
/// existing leading part is made canonical and the rest is appended.
fn resolve_existing(path: &Path) -> std::path::PathBuf {
    let mut rest = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = std::fs::canonicalize(current) {
            return rest
                .iter()
                .rev()
                .fold(canonical, |path, part| path.join(part));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                current = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

fn has_parent_component(word: &str) -> bool {
    word.split('/').any(|component| component == "..")
}

/// Whether a deny pattern matches any program `command` would run.
///
/// The pattern's command word is compared with the program actually run, by
/// folded file name and by file identity, after transparent wrappers are
/// stripped (see [`shell_policy`]). Its other words are compared with the
/// arguments as written; `*` matches anything, `/` included, so a denial is
/// never narrower than it reads. When the command cannot be analysed, its
/// parts are still checked as far as they can be read; the uncheckable rule
/// in [`Policy::decide`] keeps such commands from running unattended anyway.
fn deny_matches(pattern: &[String], command: &str, lookup: &Lookup) -> bool {
    let Some(pattern_first) = pattern.first() else {
        return false;
    };
    let (pattern_names, pattern_identity) = lookup.program(pattern_first);
    let pattern_name = pattern_names.first().cloned().unwrap_or_default();
    let matches = |argv: &[String], names: &[String], identity: Option<(u64, u64)>| {
        let program = names
            .iter()
            .any(|name| wildcard(&pattern_name, name, false))
            || (identity.is_some() && identity == pattern_identity);
        program && arguments_match(&pattern[1..], &argv[1..], false)
    };
    match shell_policy::analyze(command, lookup) {
        Some(invocations) => invocations
            .iter()
            .any(|invocation| matches(&invocation.argv, &invocation.names, invocation.identity)),
        None => best_effort_parts(command).iter().any(|argv| {
            let (names, identity) = lookup.program(&argv[0]);
            matches(argv, &names, identity)
        }),
    }
}

/// Whether `command` runs the program a deny pattern names, with an option
/// where the pattern has a fixed word (F31).
///
/// A pattern's words are compared by position, so `git push *` does not match
/// `git -C . push`. What follows an option cannot be read without knowing the
/// program's options, so such a command is one the denial cannot be checked
/// against.
fn option_displaces_pattern(
    pattern: &[String],
    invocations: &[shell_policy::Invocation],
    lookup: &Lookup,
) -> bool {
    let Some(pattern_first) = pattern.first() else {
        return false;
    };
    let (pattern_names, _) = lookup.program(pattern_first);
    let pattern_name = pattern_names.first().cloned().unwrap_or_default();
    invocations.iter().any(|invocation| {
        // By name only, the command word's and that of the file it resolves
        // to. File identity is left out: one file can answer to many names
        // (on macOS `git`, `make` and `clang` are one file), and every such
        // program run with an option would be capped.
        let program = invocation
            .names
            .iter()
            .any(|name| wildcard(&pattern_name, name, false));
        program
            && pattern[1..]
                .iter()
                .zip(&invocation.argv[1..])
                // Up to the first position where the two differ.
                .find(|(expected, word)| *expected != "*" && !wildcard(expected, word, false))
                .is_some_and(|(expected, word)| {
                    word.starts_with('-') && !expected.starts_with(['-', '*'])
                })
    })
}

/// The words of each part of a command that cannot be analysed, split at
/// every metacharacter that separates or expands. Parts that do not parse
/// are skipped.
fn best_effort_parts(command: &str) -> Vec<Vec<String>> {
    const BREAKS: &[char] = &[
        '|', ';', '&', '<', '>', '\n', '\r', '`', '$', '(', ')', '{', '}',
    ];
    command
        .split(BREAKS)
        .filter_map(|part| shell_words::split(part).ok())
        .filter(|words| !words.is_empty())
        .collect()
}

/// Whether `words` match `pattern` word for word. A pattern word may contain
/// `*` wildcards, and a pattern word that is exactly `*` matches any one
/// word; a final pattern word of exactly `*` matches any number of remaining
/// words, including none. `narrow` keeps `*` inside a word from matching
/// `/`.
fn arguments_match(pattern: &[String], words: &[String], narrow: bool) -> bool {
    let word_matches =
        |(pattern, word): (&String, &String)| pattern == "*" || wildcard(pattern, word, narrow);
    match pattern.split_last() {
        Some((last, init)) if last == "*" => {
            words.len() >= init.len() && init.iter().zip(words).all(word_matches)
        }
        _ => pattern.len() == words.len() && pattern.iter().zip(words).all(word_matches),
    }
}

/// `*` matches any run of characters, including none; with `narrow`, not
/// `/`.
fn wildcard(pattern: &str, text: &str, narrow: bool) -> bool {
    let text: Vec<char> = text.chars().collect();
    // matched[j]: the pattern read so far matches text[..j].
    let mut matched = vec![false; text.len() + 1];
    matched[0] = true;
    for p in pattern.chars() {
        let mut next = vec![false; text.len() + 1];
        if p == '*' {
            for j in 0..=text.len() {
                next[j] = matched[j] || (j > 0 && next[j - 1] && !(narrow && text[j - 1] == '/'));
            }
        } else {
            for j in 1..=text.len() {
                next[j] = matched[j - 1] && text[j - 1] == p;
            }
        }
        matched = next;
    }
    matched[text.len()]
}

/// Path patterns follow sensitive-path matching: a pattern with `/` matches at
/// any depth, a leading `/` anchors it, and a bare name matches a file name.
///
/// Letter case (finding F13): `path` is the prepared object's path, which
/// carries the names the filesystem stores where the platform reports them
/// (macOS). A denial folds case, like sensitive and blocked paths, so it
/// cannot be dodged by spelling the name differently on a case-insensitive
/// volume; on a case-sensitive one it also denies differently cased
/// siblings, which only restricts. An allow matches exactly. On macOS the
/// stored names already make `DOCS/x` read as `docs/x` when that is the
/// object opened, so an allow for `docs/**` still applies to it; where stored
/// names are unavailable (Linux case-folding directories) a differently
/// spelled request falls outside the allow and is decided as unlisted, which
/// is stricter, never looser. Write allow patterns in the case stored on disk.
fn path_matches(pattern: &str, path: &Path, fold: bool) -> bool {
    let patterns = SensitivePaths::new([pattern.to_owned()]);
    if fold {
        patterns.matches(path)
    } else {
        patterns.matches_exact(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ApprovalPolicy::{Ask, Auto, Off};
    use PolicyDecision::{Deny, Prompt, Run};
    use std::path::PathBuf;

    fn policy(always: &[&str], allowed: Option<&[&str]>, denied: &[&str]) -> Policy {
        let config = PolicyConfig {
            always_allowed: always.iter().map(|s| (*s).to_owned()).collect(),
            allowed: allowed.map(|list| list.iter().map(|s| (*s).to_owned()).collect()),
            denied: denied.iter().map(|s| (*s).to_owned()).collect(),
            always_ask: Vec::new(),
        };
        Policy::parse(&config).unwrap().0
    }

    /// The `PATH` shell commands in these tests are resolved against, so
    /// results do not depend on the test runner's own `PATH`.
    const TEST_PATH: &str = "/usr/bin:/bin";

    fn shell(command: &str) -> CallFacts<'_> {
        CallFacts {
            tool: "run_shell",
            command: Some(command),
            path: None,
            gated: true,
            sensitive: false,
            writes: true,
            cwd: None,
            search_path: Some(OsStr::new(TEST_PATH)),
        }
    }

    /// A provided tool that needs no approval.
    fn provided(tool: &str, writes: bool) -> CallFacts<'_> {
        CallFacts {
            tool,
            command: None,
            path: None,
            gated: false,
            sensitive: false,
            writes,
            cwd: None,
            search_path: None,
        }
    }

    fn read<'a>(path: &'a Path, sensitive: bool) -> CallFacts<'a> {
        CallFacts {
            tool: "read_file",
            command: None,
            path: Some(path),
            gated: sensitive,
            sensitive,
            writes: false,
            cwd: None,
            search_path: None,
        }
    }

    fn base(policy: &Policy, call: &CallFacts) -> [PolicyDecision; 3] {
        [Off, Ask, Auto].map(|mode| policy.decide(call, mode, true).decision)
    }

    #[test]
    fn off_denies_ungated_calls_that_can_change_anything() {
        let open = policy(&[], None, &[]);
        // A read-write provided tool that needs no approval runs in `ask` and
        // `auto`, but `off` still means the agent changes nothing.
        assert_eq!(base(&open, &provided("memory_put", true)), [Deny, Run, Run]);
        assert_eq!(base(&open, &provided("memory_get", false)), [Run, Run, Run]);
        // Listing it does not loosen `off`.
        let listed = policy(&["memory_put"], None, &[]);
        assert_eq!(
            base(&listed, &provided("memory_put", true)),
            [Deny, Run, Run]
        );
    }

    #[test]
    fn the_rule_table_holds_row_by_row() {
        let rules = policy(
            &["run_shell: git status"],
            Some(&["run_shell: yapcad *"]),
            &["run_shell: yapcad clean *"],
        );
        // 1. denied, in every mode, even though `allowed` also matches.
        assert_eq!(base(&rules, &shell("yapcad clean all")), [Deny, Deny, Deny]);
        // 2. an allowed list exists and the call is on no list.
        assert_eq!(base(&rules, &shell("ls")), [Deny, Deny, Deny]);
        // 3. always allowed.
        assert_eq!(base(&rules, &shell("git status")), [Deny, Run, Run]);
        // 4. allowed.
        assert_eq!(
            base(&rules, &shell("yapcad export a.step")),
            [Deny, Prompt, Run]
        );
        // 5. unlisted with no allowed list: the default behaviour.
        let open = policy(&[], None, &[]);
        assert_eq!(base(&open, &shell("ls")), [Deny, Prompt, Run]);
        let file = PathBuf::from("/work/notes.txt");
        assert_eq!(base(&open, &read(&file, false)), [Run, Run, Run]);
    }

    fn asking(always: &[&str], allowed: Option<&[&str]>, denied: &[&str], ask: &[&str]) -> Policy {
        let owned = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let config = PolicyConfig {
            always_allowed: owned(always),
            allowed: allowed.map(owned),
            denied: owned(denied),
            always_ask: owned(ask),
        };
        Policy::parse(&config).unwrap().0
    }

    fn every_mode(policy: &Policy, call: &CallFacts) -> [PolicyDecision; 4] {
        [Off, Ask, Auto, ApprovalPolicy::AutoSensitive]
            .map(|mode| policy.decide(call, mode, true).decision)
    }

    #[test]
    fn an_always_ask_call_is_put_to_a_person_in_every_mode_that_can_ask() {
        let rules = asking(&[], None, &[], &["run_shell: git push *"]);
        assert_eq!(
            every_mode(&rules, &shell("git push origin main")),
            [Deny, Prompt, Prompt, Prompt]
        );
        // Other commands keep the mode's own behaviour.
        assert_eq!(
            every_mode(&rules, &shell("git status")),
            [Deny, Prompt, Run, Run]
        );
        // An allow entry does not get the call past it, in either list.
        for rules in [
            asking(&["run_shell"], None, &[], &["run_shell: git push *"]),
            asking(
                &[],
                Some(&["run_shell: git *"]),
                &[],
                &["run_shell: git push *"],
            ),
        ] {
            assert_eq!(
                every_mode(&rules, &shell("git push origin main")),
                [Deny, Prompt, Prompt, Prompt]
            );
        }
        // A denial is stricter and wins, and so does not being listed.
        let denied = asking(
            &[],
            None,
            &["run_shell: git push *"],
            &["run_shell: git push *"],
        );
        assert_eq!(
            every_mode(&denied, &shell("git push origin main")),
            [Deny, Deny, Deny, Deny]
        );
        let unlisted = asking(
            &[],
            Some(&["run_shell: ls"]),
            &[],
            &["run_shell: git push *"],
        );
        assert_eq!(
            every_mode(&unlisted, &shell("git push origin main")),
            [Deny, Deny, Deny, Deny]
        );
        // The decision names the entry.
        let ruled = rules.decide(&shell("git push origin main"), Auto, true);
        assert_eq!(
            ruled.basis,
            DecisionBasis::Entry {
                layer: PolicyLayer::Base,
                list: PolicyList::AlwaysAsk,
                entry: "run_shell: git push *".into(),
            }
        );
    }

    /// An `always_ask` entry is matched as a denial is, so the ways round a
    /// denial (F19, F31) do not get a command past it unasked.
    #[test]
    fn an_always_ask_entry_cannot_be_dodged_by_how_a_command_is_written() {
        let rules = asking(&["run_shell"], None, &[], &["run_shell: rm *"]);
        assert_eq!(
            every_mode(&rules, &shell("make all")),
            [Deny, Run, Run, Run]
        );
        for command in [
            "rm -rf build",
            "/bin/rm -rf build",
            "command rm -rf build",
            "RM -rf build",
            "echo done; rm -rf build",
            "true && rm -rf build",
            // Not readable reliably enough to know it is not `rm`.
            "$(echo rm) -rf build",
            "${RM:-rm} -rf build",
            "FOO=1 rm -rf build",
            "r? -rf build",
        ] {
            assert_eq!(
                every_mode(&rules, &shell(command)),
                [Deny, Prompt, Prompt, Prompt],
                "{command}"
            );
        }
    }

    #[test]
    fn always_ask_covers_tools_and_paths_and_an_overlay_may_add_it() {
        let secrets = Path::new("/work/deploy/prod.env");
        let rules = asking(
            &[],
            None,
            &[],
            &["write_file: /work/deploy/*", "memory_store"],
        );
        assert_eq!(
            every_mode(&rules, &write("write_file", secrets)),
            [Deny, Prompt, Prompt, Prompt]
        );
        assert_eq!(
            every_mode(&rules, &provided("memory_store", false)),
            [Deny, Prompt, Prompt, Prompt]
        );
        // A client's overlay can only restrict, and asking is a restriction.
        let both = ApprovalRules {
            base: policy(&["run_shell"], None, &[]),
            overlay: Some(asking(&[], None, &[], &["run_shell: terraform apply *"])),
        };
        let ruled = both.decide_with_basis(&shell("terraform apply -auto-approve"), Auto);
        assert_eq!(ruled.decision, Prompt);
        assert_eq!(ruled.basis.layer(), Some(PolicyLayer::Overlay));
        assert_eq!(both.decide(&shell("terraform plan"), Auto), Run);
    }

    #[test]
    fn a_policy_without_always_ask_keeps_its_identity_and_overrides_are_reported() {
        let written = PolicyConfig {
            always_allowed: vec!["run_shell".into()],
            allowed: None,
            denied: vec!["run_shell: rm *".into()],
            always_ask: Vec::new(),
        };
        let encoded = serde_json::to_string(&written).unwrap();
        assert!(!encoded.contains("always_ask"), "{encoded}");
        let with = PolicyConfig {
            always_ask: vec!["run_shell: git push *".into()],
            ..written.clone()
        };
        assert_ne!(policy_identity(&written), policy_identity(&with));
        assert!(!with.is_empty());
        assert!(
            !PolicyConfig {
                always_ask: vec!["run_shell".into()],
                ..Default::default()
            }
            .is_empty()
        );

        let (_, warnings) = Policy::parse(&PolicyConfig {
            always_allowed: vec!["run_shell: git push *".into()],
            allowed: None,
            denied: vec!["run_shell: rm *".into()],
            always_ask: vec!["run_shell: git push *".into(), "run_shell: rm *".into()],
        })
        .unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("still asks")));
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("always_ask entry") && w.contains("no effect"))
        );
    }

    #[test]
    fn listed_read_only_tools_are_denied_in_off_mode() {
        let file = PathBuf::from("/work/notes.txt");
        let rules = policy(&["read_file"], None, &[]);
        assert_eq!(base(&rules, &read(&file, false)), [Deny, Run, Run]);
    }

    #[test]
    fn sensitive_paths_keep_their_prompt_unless_the_host_names_them() {
        let secret = PathBuf::from("/work/config/.env");
        let by_tool = policy(&["read_file"], None, &[]);
        assert_eq!(base(&by_tool, &read(&secret, true)), [Deny, Prompt, Run]);
        let by_path = policy(&["read_file: config/.env"], None, &[]);
        assert_eq!(base(&by_path, &read(&secret, true)), [Deny, Run, Run]);
        // An overlay naming the path cannot skip the prompt.
        let overlay = by_path.decide(&read(&secret, true), Ask, false);
        assert_eq!(overlay.decision, Prompt);
    }

    fn write<'a>(tool: &'a str, path: &'a Path) -> CallFacts<'a> {
        CallFacts {
            tool,
            command: None,
            path: Some(path),
            gated: true,
            sensitive: false,
            writes: true,
            cwd: None,
            search_path: None,
        }
    }

    #[test]
    fn write_tools_take_path_rules_and_a_read_denial_covers_edit_file() {
        let deny = policy(&[], None, &["write_file: .git/**", "read_file: secrets/**"]);
        let hook = PathBuf::from("/work/.git/hooks/pre-commit");
        assert_eq!(base(&deny, &write("write_file", &hook)), [Deny, Deny, Deny]);
        let source = PathBuf::from("/work/src/main.rs");
        assert_eq!(
            base(&deny, &write("write_file", &source)),
            [Deny, Prompt, Run]
        );
        // edit_file reads what it changes, so a path closed to read_file is
        // closed to it too; write_file, which reads nothing, is not.
        let secret = PathBuf::from("/work/secrets/x");
        assert_eq!(
            base(&deny, &write("edit_file", &secret)),
            [Deny, Deny, Deny]
        );
        assert_eq!(
            base(&deny, &write("write_file", &secret)),
            [Deny, Prompt, Run]
        );
        // A read_file allow grants edit_file nothing.
        let allow = policy(&["read_file: docs/**"], None, &[]);
        let doc = PathBuf::from("/work/docs/a.md");
        assert_eq!(base(&allow, &write("edit_file", &doc)), [Deny, Prompt, Run]);
        // Allows by path work for the write tools.
        let allowed = policy(&["edit_file: docs/**"], None, &[]);
        assert_eq!(base(&allowed, &write("edit_file", &doc)), [Deny, Run, Run]);
    }

    /// F13: a path denial cannot be dodged by letter case, and an allow
    /// does not become easier to satisfy.
    #[test]
    fn f13_path_denials_ignore_case_and_allows_do_not() {
        let deny = policy(&[], None, &["read_file: secrets/**", "read_file: *.pem"]);
        for path in [
            "/work/secrets/token",
            "/work/SECRETS/token",
            "/work/Secrets/deep/token",
            "/work/server.PEM",
            "/work/\u{17F}ecrets/token",
        ] {
            let path = PathBuf::from(path);
            assert_eq!(
                base(&deny, &read(&path, false)),
                [Deny, Deny, Deny],
                "f13: {} must be denied",
                path.display()
            );
        }
        // An allow list matches exactly: a differently cased path is unlisted
        // and therefore denied, never allowed by folding.
        let allow = policy(&[], Some(&["read_file: docs/**"]), &[]);
        let listed = PathBuf::from("/work/docs/a.md");
        let cased = PathBuf::from("/work/DOCS/a.md");
        assert_eq!(base(&allow, &read(&listed, false)), [Deny, Prompt, Run]);
        assert_eq!(base(&allow, &read(&cased, false)), [Deny, Deny, Deny]);
        // The host naming a sensitive path lifts its prompt only exactly.
        let named = policy(&["read_file: config/.env"], None, &[]);
        let spelled = PathBuf::from("/work/config/.ENV");
        assert_eq!(base(&named, &read(&spelled, true)), [Deny, Prompt, Run]);
    }

    #[test]
    fn an_overlay_can_only_restrict() {
        let host = policy(&["run_shell: make *"], None, &[]);
        let quiet = ApprovalRules {
            base: host.clone(),
            overlay: Some(policy(&[], None, &[])),
        };
        // A silent overlay leaves the host's decision alone.
        assert_eq!(quiet.decide(&shell("make all"), Ask), Run);
        assert_eq!(quiet.decide(&shell("ls"), Ask), Prompt);
        // An overlay that always allows more cannot loosen the host.
        let looser = ApprovalRules {
            base: host.clone(),
            overlay: Some(policy(&["run_shell"], None, &[])),
        };
        assert_eq!(looser.decide(&shell("rm -rf build"), Ask), Prompt);
        // An overlay can deny, demote to a prompt, or close the list.
        let stricter = ApprovalRules {
            base: host.clone(),
            overlay: Some(policy(
                &[],
                Some(&["run_shell: make test"]),
                &["run_shell: make clean"],
            )),
        };
        assert_eq!(stricter.decide(&shell("make clean"), Auto), Deny);
        assert_eq!(stricter.decide(&shell("make test"), Ask), Prompt);
        assert_eq!(stricter.decide(&shell("make all"), Auto), Deny);
        // With no overlay the host's policy decides alone.
        let alone = ApprovalRules {
            base: host,
            overlay: None,
        };
        assert_eq!(alone.decide(&shell("make all"), Ask), Run);
    }

    #[test]
    fn compound_commands_never_match_allow_patterns_but_do_match_denials() {
        let rules = policy(&["run_shell: ls *"], None, &["run_shell: rm *"]);
        assert_eq!(base(&rules, &shell("ls -la")), [Deny, Run, Run]);
        // Chained onto an allowed command: falls back to the default.
        assert_eq!(base(&rules, &shell("ls; touch x")), [Deny, Prompt, Run]);
        // A substitution cannot be checked against the denial: never unattended.
        assert_eq!(base(&rules, &shell("ls $(whoami)")), [Deny, Prompt, Deny]);
        assert_eq!(base(&rules, &shell("ls > out")), [Deny, Prompt, Run]);
        // A denied command anywhere in the chain is denied.
        assert_eq!(base(&rules, &shell("ls && rm -rf x")), [Deny, Deny, Deny]);
        assert_eq!(
            base(&rules, &shell("echo ok | rm -f y")),
            [Deny, Deny, Deny]
        );
        // A bare run_shell entry matches compound commands too.
        let bare = policy(&["run_shell"], None, &[]);
        assert_eq!(base(&bare, &shell("ls | wc -l")), [Deny, Run, Run]);
    }

    #[test]
    fn commands_a_denial_cannot_be_checked_against_never_run_unattended() {
        // Everything but `rm` runs: the configuration a denial must protect.
        let rules = policy(&["run_shell"], None, &["run_shell: rm *"]);
        assert_eq!(base(&rules, &shell("make all")), [Deny, Run, Run]);
        assert_eq!(base(&rules, &shell("ls | wc -l")), [Deny, Run, Run]);
        assert_eq!(base(&rules, &shell("rm -rf build")), [Deny, Deny, Deny]);
        // Quoted separators are read as literal text, and a command word that
        // still names `rm` is denied outright.
        for command in [
            "rm -rf \"build;\"",
            "rm -rf 'a|b' build",
            "~/bin/rm -rf build",
        ] {
            assert_eq!(
                base(&rules, &shell(command)),
                [Deny, Deny, Deny],
                "{command}"
            );
        }
        for command in [
            // Substitutions hide the command word.
            "$(echo rm) -rf build",
            "`echo rm` -rf build",
            "${RM:-rm} -rf build",
            // Expansions and assignments change what the shell runs.
            "{rm,-rf,build}",
            "r{m,} -rf build",
            "FOO=1 rm -rf build",
            "=rm -rf build",
            "r? -rf build",
        ] {
            assert_eq!(
                base(&rules, &shell(command)),
                [Deny, Prompt, Deny],
                "{command}"
            );
        }
        // The same commands without a shell denial follow the other rules.
        let open = policy(&["run_shell"], None, &[]);
        assert_eq!(
            base(&open, &shell("$(echo rm) -rf build")),
            [Deny, Run, Run]
        );
        // An overlay's denial fails closed in the same way.
        let rules = ApprovalRules {
            base: policy(&["run_shell"], None, &[]),
            overlay: Some(policy(&[], None, &["run_shell: rm *"])),
        };
        assert_eq!(rules.decide(&shell("`echo rm` -rf build"), Auto), Deny);
        assert_eq!(rules.decide(&shell("`echo rm` -rf build"), Ask), Prompt);
    }

    #[test]
    fn allow_patterns_need_a_plain_command_word() {
        let rules = policy(&["run_shell: make *"], None, &[]);
        assert_eq!(base(&rules, &shell("make all")), [Deny, Run, Run]);
        assert_eq!(
            base(&rules, &shell("CC=evil make all")),
            [Deny, Prompt, Run]
        );
        assert_eq!(base(&rules, &shell("make{,} all")), [Deny, Prompt, Run]);
    }

    #[test]
    fn quoting_cannot_smuggle_a_second_command_past_a_pattern() {
        let rules = policy(&["run_shell: echo *"], Some(&[]), &[]);
        assert_eq!(base(&rules, &shell("echo hello world")), [Deny, Run, Run]);
        // A quoted separator is one literal argument: still one `echo`.
        assert_eq!(base(&rules, &shell("echo 'a;b'")), [Deny, Run, Run]);
        assert_eq!(base(&rules, &shell("echo a;b")), [Deny, Deny, Deny]);
        assert_eq!(base(&rules, &shell("echo \"$(id)\"")), [Deny, Deny, Deny]);
    }

    #[test]
    fn word_patterns_match_exactly_or_with_wildcards() {
        let words = |text: &str| shell_words::split(text).unwrap();
        let allows = |pattern: &str, command: &str| allow_matches(&words(pattern), command, None);
        assert!(allows("git status", "git status"));
        assert!(!allows("git status", "git status -s"));
        assert!(allows("git *", "git"));
        assert!(allows("git *", "git log --oneline"));
        assert!(allows("yapcad export *.step", "yapcad export part.step"));
        assert!(!allows("yapcad export *.step", "yapcad export part.stl"));
        assert!(wildcard("a*b*c", "aXXbYYc", false));
        assert!(!wildcard("a*b*c", "aXXc", false));
        assert!(wildcard("*", "", true));
        assert!(wildcard("a*", "a/b", false));
        assert!(!wildcard("a*", "a/b", true));
    }

    /// The configuration a shell denial must protect: everything but `rm`.
    fn everything_but_rm() -> Policy {
        policy(&["run_shell"], None, &["run_shell: rm *"])
    }

    #[test]
    fn f19_the_reported_bypasses_never_run_unattended() {
        let rules = everything_but_rm();
        for command in [
            "RM -rf build",
            "hash x=/bin/rm; x -rf build",
            "ln -s /bin/rm r && ./r -rf build",
            "repeat 1 rm -rf build",
            "time rm -rf build",
            "coproc rm -rf build",
            "exec rm -rf build",
            "nohup rm -rf build",
            "sh -c 'rm -rf build'",
            "bash -c 'rm -rf build'",
            "/bin/rm -rf build",
            "/usr/bin/rm -rf build",
            "find . -delete",
            "find . -name '*.o' -exec rm {} +",
            "command rm -rf build",
            "env -i rm -rf build",
            "builtin command rm -rf build",
            "echo build | xargs rm -rf",
            "sudo rm -rf build",
            "python3 -c 'import shutil; shutil.rmtree(\"build\")'",
            "perl -e 'system(\"rm -rf build\")'",
            "echo 'rm -rf build' | sh",
            "awk 'BEGIN{system(\"rm -rf build\")}'",
            "sed 's/.*/rm -rf build/e' list",
            "eval rm -rf build",
            ". ./script",
            "git -c alias.x='!rm -rf build' x",
            "cp /bin/rm ~/bin/x; x -rf build",
            "cat /bin/rm > rr && ./rr -rf build",
            "rm -rf \"build;\"",
            // Quoting and escaping the command word.
            "r''m -rf build",
            "\\rm -rf build",
            "'rm' -rf build",
            "\"rm\" -rf build",
            "r\\m -rf build",
            // Wrapper flags the parser does not see through.
            "env -S 'rm -rf build'",
            "command -p rm -rf build",
            "exec -a x rm -rf build",
            "nohup -- rm -rf build",
            "time -- rm -rf build",
        ] {
            let decided = base(&rules, &shell(command));
            assert!(
                decided[1] != Run && decided[2] != Run,
                "{command}: {decided:?}"
            );
        }
    }

    #[test]
    fn f31_programs_that_run_a_command_never_run_unattended_under_a_denial() {
        let rules = everything_but_rm();
        for command in [
            "arch -arm64 rm -rf build",
            "tmux new-session -d 'rm -rf build'",
            "screen -dm rm -rf build",
            "vim -c '!rm -rf build' -c q",
            "nvim --headless -c '!rm -rf build' -c q",
            "emacs --batch --eval '(delete-directory \"build\" t)'",
            "ssh localhost rm -rf build",
            "npx rimraf build",
            "bunx rimraf build",
            "uvx some-tool build",
            "npm exec -- rimraf build",
            "npm --prefix . exec rimraf build",
            "pnpm dlx rimraf build",
            "uv run rm -rf build",
            "poetry run rm -rf build",
            "bundle exec rm -rf build",
            "docker run -v .:/w alpine rm -rf /w/build",
            "kubectl exec pod -- rm -rf build",
            "entr rm -rf build",
            "xcrun rm -rf build",
        ] {
            assert_eq!(
                base(&rules, &shell(command)),
                [Deny, Prompt, Deny],
                "{command}"
            );
        }
        // The same programs used otherwise are read as before.
        for command in ["npm install", "npm run build", "docker ps", "uv sync"] {
            assert_eq!(base(&rules, &shell(command)), [Deny, Run, Run], "{command}");
        }
    }

    #[test]
    fn f31_an_option_where_a_denial_has_a_fixed_word_makes_the_command_uncheckable() {
        let rules = policy(&["run_shell"], None, &["run_shell: git push *"]);
        assert_eq!(
            base(&rules, &shell("git push origin main")),
            [Deny, Deny, Deny]
        );
        for command in [
            "git -C . push",
            "git --no-pager push origin main",
            "git --git-dir=.git push",
            "command git -C . push",
            "ls && git -C . push",
            "/usr/bin/git -C . push",
        ] {
            assert_eq!(
                base(&rules, &shell(command)),
                [Deny, Prompt, Deny],
                "{command}"
            );
        }
        // Another subcommand, or another program, is not affected.
        for command in ["git status", "git log --oneline -5", "ls -la", "make -j4"] {
            assert_eq!(base(&rules, &shell(command)), [Deny, Run, Run], "{command}");
        }
        // A pattern whose own word is an option is compared as written.
        let rules = policy(&["run_shell"], None, &["run_shell: rm -rf *"]);
        assert_eq!(base(&rules, &shell("rm -r build")), [Deny, Run, Run]);
        assert_eq!(base(&rules, &shell("rm -rf build")), [Deny, Deny, Deny]);
        // A later fixed word is covered as well.
        let rules = policy(&["run_shell"], None, &["run_shell: gh repo delete *"]);
        assert_eq!(
            base(&rules, &shell("gh repo --verbose delete x")),
            [Deny, Prompt, Deny]
        );
        assert_eq!(base(&rules, &shell("gh repo view")), [Deny, Run, Run]);
    }

    #[test]
    fn f31_an_allow_for_a_directory_does_not_follow_a_link_out_of_it() {
        let temporary = tempfile::TempDir::new().unwrap();
        let root = std::fs::canonicalize(temporary.path()).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        std::fs::write(root.join("docs/guide.md"), "guide").unwrap();
        std::fs::write(root.join("outside/secret"), "secret").unwrap();
        std::os::unix::fs::symlink(root.join("outside/secret"), root.join("docs/link")).unwrap();
        std::os::unix::fs::symlink(root.join("docs/guide.md"), root.join("docs/inside")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("docs/dir")).unwrap();

        let absolute = format!("run_shell: cat {}/docs/*", root.display());
        let rules = policy(&["run_shell: cat docs/*", &absolute], None, &[]);
        let decide = |command: &str| {
            let call = CallFacts {
                cwd: Some(&root),
                ..shell(command)
            };
            base(&rules, &call)
        };
        assert_eq!(decide("cat docs/guide.md"), [Deny, Run, Run]);
        // A link that stays in the directory, and a file not yet there.
        assert_eq!(decide("cat docs/inside"), [Deny, Run, Run]);
        assert_eq!(decide("cat docs/new.md"), [Deny, Run, Run]);
        assert_eq!(decide("cat docs/link"), [Deny, Prompt, Run]);
        assert_eq!(
            decide(&format!("cat {}/docs/guide.md", root.display())),
            [Deny, Run, Run]
        );
        assert_eq!(
            decide(&format!("cat {}/docs/link", root.display())),
            [Deny, Prompt, Run]
        );
    }

    #[test]
    fn f19_wrappers_and_spellings_of_a_denied_program_are_denied() {
        let rules = everything_but_rm();
        for command in [
            "RM -rf build",
            "/bin/rm -rf build",
            "command rm -rf build",
            "exec rm -rf build",
            "nohup rm -rf build",
            "time -p rm -rf build",
            "env A=1 rm -rf build",
            "ls && rm -rf build",
            "rm -rf \"build;\"",
        ] {
            assert_eq!(
                base(&rules, &shell(command)),
                [Deny, Deny, Deny],
                "{command}"
            );
        }
    }

    #[test]
    fn f19_a_symlink_to_a_denied_program_is_denied() {
        let rm = ["/bin/rm", "/usr/bin/rm"]
            .into_iter()
            .map(Path::new)
            .find(|path| path.exists())
            .expect("rm is installed");
        let temporary = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(rm, temporary.path().join("tidy")).unwrap();
        std::fs::hard_link(
            std::fs::canonicalize(rm).unwrap(),
            temporary.path().join("sweep"),
        )
        .ok();
        let path = format!("{}:{TEST_PATH}", temporary.path().display());
        let rules = everything_but_rm();
        for command in ["./tidy -rf build", "tidy -rf build"] {
            let call = CallFacts {
                cwd: Some(temporary.path()),
                search_path: Some(OsStr::new(&path)),
                ..shell(command)
            };
            assert_eq!(base(&rules, &call), [Deny, Deny, Deny], "{command}");
        }
        // A hard link has another name but the same file.
        if temporary.path().join("sweep").exists() {
            let call = CallFacts {
                cwd: Some(temporary.path()),
                search_path: Some(OsStr::new(&path)),
                ..shell("sweep -rf build")
            };
            assert_eq!(base(&rules, &call), [Deny, Deny, Deny]);
        }
    }

    #[test]
    fn f34_an_allow_entry_matches_no_command_that_redirects_to_or_from_a_file() {
        let pattern = |text: &str| text.split(' ').map(String::from).collect::<Vec<_>>();
        // The file after `<` is the program an interpreter runs, and it is
        // not among the words the entry is compared with.
        for (entry, command) in [
            ("sh", "sh < payload.sh"),
            ("sh", "sh 0< payload.sh"),
            ("sh", "sh<payload.sh"),
            ("sh", "sh <> payload.sh"),
            ("python3", "python3 < payload.py"),
            ("cat *", "cat < notes.txt"),
            ("cat *", "cat notes.txt < other.txt"),
            // The shell reads these as a file to write, not a descriptor.
            ("make *", "make >&1build.log"),
            ("make *", "make >&2-x"),
            ("make *", "make >&build.log"),
            ("make *", "make > build.log"),
            ("make *", "make &> build.log"),
            ("echo tag hello", "echo >&2tag hello"),
            ("make *", "make <&input"),
        ] {
            assert!(
                !allow_matches(&pattern(entry), command, None),
                "{entry:?} matched {command:?}"
            );
        }
        // Copying or closing a descriptor names no file.
        for (entry, command) in [
            ("make *", "make 2>&1"),
            ("make *", "make test 2>&1"),
            ("make *", "make >&2"),
            ("make *", "make 2>&-"),
            ("make *", "make <&0"),
            ("make *", "make 2>&1 test"),
        ] {
            assert!(
                allow_matches(&pattern(entry), command, None),
                "{entry:?} refused {command:?}"
            );
        }
    }

    #[test]
    fn f19_ordinary_commands_still_run_under_a_denial() {
        let rules = everything_but_rm();
        for command in [
            "git status",
            "make test",
            "yapcad export a.step",
            "ls -la | wc -l",
            "cargo build 2>&1 | tail -n 5",
            "make > build.log 2>&1",
            "grep -rn foo src && echo found",
            "command -v rm",
            "sed -n '/error/p' log",
            "awk -f report.awk data",
            "find . -name '*.rs'",
        ] {
            assert_eq!(base(&rules, &shell(command)), [Deny, Run, Run], "{command}");
        }
        // Under a denial, a command that is fully understood but runs a file
        // an earlier part may have written is not.
        for command in ["make && ./out/tool", "curl -o x http://h; ls"] {
            assert_eq!(
                base(&rules, &shell(command)),
                [Deny, Prompt, Deny],
                "{command}"
            );
        }
    }

    #[test]
    fn f19_allow_patterns_do_not_cross_directories_or_expand() {
        let rules = policy(
            &["run_shell: rm -rf build/*", "run_shell: cat docs/*"],
            None,
            &[],
        );
        assert_eq!(base(&rules, &shell("rm -rf build/out")), [Deny, Run, Run]);
        assert_eq!(base(&rules, &shell("cat docs/guide.md")), [Deny, Run, Run]);
        for command in [
            "rm -rf build/../..",
            "rm -rf build/a/../../..",
            "cat docs/../../../etc/passwd",
            "cat docs/sub/file",
            "cat docs/*",
            "cat docs/~",
            "rm -rf build/[a-z]",
        ] {
            assert_eq!(
                base(&rules, &shell(command)),
                [Deny, Prompt, Run],
                "{command}"
            );
        }
        // Quoted, the same characters are literal and the pattern applies.
        assert_eq!(base(&rules, &shell("cat 'docs/*'")), [Deny, Run, Run]);
    }

    #[test]
    fn invalid_entries_are_rejected() {
        for entry in [
            "",
            ":x",
            "run_shell:",
            "read_file: ",
            "delegate_task: x",
            "bad name",
        ] {
            let config = PolicyConfig {
                denied: vec![entry.to_owned()],
                ..PolicyConfig::default()
            };
            assert!(Policy::parse(&config).is_err(), "accepted {entry:?}");
        }
    }

    #[test]
    fn overridden_allow_entries_are_reported() {
        let config = PolicyConfig {
            always_allowed: vec!["run_shell: make *".into(), "read_file".into()],
            allowed: Some(vec!["run_shell: git push *".into()]),
            denied: vec!["run_shell: git push *".into(), "read_file".into()],
            always_ask: Vec::new(),
        };
        let (_, warnings) = Policy::parse(&config).unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("\"read_file\""))
        );
        assert!(warnings.iter().any(|warning| warning.contains("git push")));
    }

    fn rules(base: Policy, overlay: Option<Policy>) -> ApprovalRules {
        ApprovalRules { base, overlay }
    }

    fn entry(layer: PolicyLayer, list: PolicyList, entry: &str) -> DecisionBasis {
        DecisionBasis::Entry {
            layer,
            list,
            entry: entry.into(),
        }
    }

    #[test]
    fn decisions_name_the_entry_that_made_them() {
        use PolicyLayer::Base;
        let policy = policy(
            &["run_shell: git status"],
            Some(&["run_shell: cargo *"]),
            &["  run_shell: rm *  "],
        );
        let rules = rules(policy, None);
        let decide = |command, mode| rules.decide_with_basis(&shell(command), mode);

        let denied = decide("rm -rf target", Auto);
        assert_eq!(denied.decision, Deny);
        // As written, without the surrounding whitespace.
        assert_eq!(
            denied.basis,
            entry(Base, PolicyList::Denied, "run_shell: rm *")
        );
        // A part of a compound command is named the same way.
        assert_eq!(
            decide("cargo build && rm x", Auto).basis,
            entry(Base, PolicyList::Denied, "run_shell: rm *")
        );

        let always = decide("git status", Ask);
        assert_eq!(always.decision, Run);
        assert_eq!(
            always.basis,
            entry(Base, PolicyList::AlwaysAllowed, "run_shell: git status")
        );

        let allowed = decide("cargo test", Ask);
        assert_eq!(allowed.decision, Prompt);
        assert_eq!(
            allowed.basis,
            entry(Base, PolicyList::Allowed, "run_shell: cargo *")
        );
        // In `off` mode the entry still matched; the mode denied it.
        let off = decide("cargo test", Off);
        assert_eq!(off.decision, Deny);
        assert_eq!(
            off.basis,
            entry(Base, PolicyList::Allowed, "run_shell: cargo *")
        );

        let unlisted = decide("make", Auto);
        assert_eq!(unlisted.decision, Deny);
        assert_eq!(unlisted.basis, DecisionBasis::NotListed { layer: Base });
    }

    #[test]
    fn unlisted_calls_and_uncheckable_commands_say_so() {
        let rules = rules(policy(&[], None, &["run_shell: rm *"]), None);
        let plain = rules.decide_with_basis(&shell("ls"), Ask);
        assert_eq!(plain.decision, Prompt);
        assert_eq!(plain.basis, DecisionBasis::ModeDefault);

        // Allowed by the mode, but a denial cannot be checked against it.
        let uncheckable = rules.decide_with_basis(&shell("echo $(whoami)"), Auto);
        assert_eq!(uncheckable.decision, Deny);
        assert_eq!(
            uncheckable.basis,
            DecisionBasis::UncheckableCommand {
                layer: PolicyLayer::Base
            }
        );
        // When the rules already decide as strictly, they are the basis.
        let no_policy = ApprovalRules::default();
        assert_eq!(
            no_policy
                .decide_with_basis(&shell("echo $(whoami)"), Auto)
                .basis,
            DecisionBasis::ModeDefault
        );
    }

    #[test]
    fn the_stricter_layer_is_the_basis() {
        use PolicyLayer::{Base, Overlay};
        let base = policy(&["run_shell"], None, &[]);
        let overlay = policy(&[], None, &["run_shell: git push *"]);
        let rules = rules(base, Some(overlay));

        let push = rules.decide_with_basis(&shell("git push origin main"), Ask);
        assert_eq!(push.decision, Deny);
        assert_eq!(
            push.basis,
            entry(Overlay, PolicyList::Denied, "run_shell: git push *")
        );

        // The overlay is silent and so no stricter: the base decided.
        let status = rules.decide_with_basis(&shell("git status"), Ask);
        assert_eq!(status.decision, Run);
        assert_eq!(
            status.basis,
            entry(Base, PolicyList::AlwaysAllowed, "run_shell")
        );

        // On a tie the base is reported.
        let strict_base = policy(&[], None, &["run_shell: git push *"]);
        let rules = super::ApprovalRules {
            base: strict_base,
            overlay: Some(policy(&[], None, &["run_shell: git *"])),
        };
        assert_eq!(
            rules
                .decide_with_basis(&shell("git push x"), Ask)
                .basis
                .layer(),
            Some(Base)
        );
    }

    #[test]
    fn policy_identity_is_the_hash_of_what_was_written() {
        let config = |denied: &[&str]| PolicyConfig {
            denied: denied.iter().map(|s| (*s).to_owned()).collect(),
            ..PolicyConfig::default()
        };
        assert_eq!(
            Policy::parse(&PolicyConfig::default())
                .unwrap()
                .0
                .identity(),
            None
        );
        let (policy, _) = Policy::parse(&config(&["run_shell: rm *"])).unwrap();
        let identity = policy.identity().unwrap();
        assert_eq!(identity.len(), 64);
        assert_eq!(Some(identity.to_owned()), policy_identity(policy.config()));
        // Stable for the same text, different for any other.
        assert_eq!(
            Policy::parse(&config(&["run_shell: rm *"]))
                .unwrap()
                .0
                .identity(),
            Some(identity)
        );
        assert_ne!(
            Policy::parse(&config(&["run_shell: rm -r *"]))
                .unwrap()
                .0
                .identity(),
            Some(identity)
        );
        // An empty `allowed` list denies everything, so it is a policy.
        let deny_all = PolicyConfig {
            allowed: Some(Vec::new()),
            ..PolicyConfig::default()
        };
        assert!(Policy::parse(&deny_all).unwrap().0.identity().is_some());
    }
}
