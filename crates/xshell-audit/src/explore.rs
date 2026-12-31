//! Reading an audit directory for a person: every log is verified as it is
//! read, records are grouped by the xshell session they belong to, and a log
//! that is still being written can be followed.
//!
//! Nothing here returns a record that did not pass verification. A log that
//! fails is kept up to the line before the failure, and the failure is part
//! of what the reader is shown.

use crate::model::{AuditCheckpoint, AuditEvent, AuditRecord};
use crate::verify::{CheckpointIndex, LogVerifier, TrustedKey, VerifiedEntry};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The directory `xshell-auditd` writes: `sessions/<id>.jsonl`,
/// `checkpoints.jsonl` and `signing-key.pub`.
#[derive(Debug, Clone)]
pub struct AuditDirectory {
    root: PathBuf,
}

impl AuditDirectory {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// The public key beside the logs. Whoever can rewrite the logs can
    /// usually rewrite it too; authenticity needs a copy kept elsewhere.
    pub fn public_key(&self) -> PathBuf {
        self.root.join("signing-key.pub")
    }

    pub fn index_path(&self) -> PathBuf {
        self.root.join("checkpoints.jsonl")
    }

    /// Every session log, in name order.
    pub fn log_paths(&self) -> Result<Vec<PathBuf>> {
        let directory = self.sessions_dir();
        let mut paths = Vec::new();
        for entry in fs::read_dir(&directory)
            .with_context(|| format!("cannot read audit sessions in {}", directory.display()))?
        {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths)
    }
}

/// An xshell session as audit records name it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionRef {
    pub id: String,
    pub name: String,
}

/// Where a record sits in its log: whose session, which turn, how deep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordContext {
    /// The xshell session the record belongs to. `None` in a log that never
    /// names one: a standalone CLI, or a service probe.
    pub session: Option<SessionRef>,
    pub turn: Option<String>,
    /// 1 inside a turn, plus 1 for each level of subagent the record is
    /// about.
    pub depth: usize,
}

/// Follows one log's records in order and places each one.
///
/// A record belongs to the session of the latest attach or detach record
/// before it. The daemon's log for a session starts with its attach record; a
/// CLI's log holds one for each session it attached to.
#[derive(Debug, Clone, Default)]
pub struct ContextTracker {
    session: Option<SessionRef>,
    turn: Option<String>,
    /// The subagents running, by scope, in the order they started.
    agents: Vec<String>,
}

impl ContextTracker {
    pub fn observe(&mut self, event: &AuditEvent) -> RecordContext {
        match event {
            AuditEvent::LogicalSessionAttached {
                session_id, name, ..
            }
            | AuditEvent::LogicalSessionDetached {
                session_id, name, ..
            } => {
                self.session = Some(SessionRef {
                    id: session_id.clone(),
                    name: name.clone(),
                });
                self.context(self.agents.len())
            }
            AuditEvent::TurnStarted { turn_id, .. } => {
                self.turn = None;
                self.agents.clear();
                let mut context = self.context(0);
                context.turn = Some(turn_id.clone());
                self.turn = Some(turn_id.clone());
                context
            }
            AuditEvent::TurnFinished { turn_id, .. } => {
                self.turn = None;
                self.agents.clear();
                let mut context = self.context(0);
                context.turn = Some(turn_id.clone());
                context
            }
            // A subagent's own brackets sit at its parent's depth.
            AuditEvent::SubagentStarted { agent, .. } => {
                let context = self.context(levels(agent) - 1);
                self.agents.push(agent.clone());
                context
            }
            AuditEvent::SubagentFinished { agent, .. } => {
                match self.agents.iter().rposition(|running| running == agent) {
                    Some(at) => {
                        self.agents.remove(at);
                    }
                    None => {
                        self.agents.pop();
                    }
                }
                self.context(levels(agent) - 1)
            }
            event => {
                let levels = self.agent_of(event).map_or_else(
                    // Before format 18 subagents ran one at a time and their
                    // records did not name them: a record within a
                    // subagent's brackets is its.
                    || self.agents.len(),
                    levels,
                );
                self.context(levels)
            }
        }
    }

    /// The subagent a record is about: the one its `agent` field names, or
    /// the running one whose scope prefixes its call id.
    fn agent_of<'e>(&'e self, event: &'e AuditEvent) -> Option<&'e str> {
        if let Some(agent) = event.agent() {
            return Some(agent);
        }
        let call_id = match event {
            AuditEvent::ToolRequested { call_id, .. }
            | AuditEvent::ToolDecision { call_id, .. }
            | AuditEvent::ToolResult { call_id, .. } => call_id,
            _ => return None,
        };
        self.agents
            .iter()
            .filter(|agent| {
                call_id
                    .strip_prefix(agent.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
            .max_by_key(|agent| agent.len())
            .map(String::as_str)
    }

    fn context(&self, agent_levels: usize) -> RecordContext {
        RecordContext {
            session: self.session.clone(),
            turn: self.turn.clone(),
            depth: usize::from(self.turn.is_some()) + agent_levels,
        }
    }
}

/// How many levels of subagent a scope names: 1 for `delegate-1`, 2 for
/// `delegate-1/delegate-2`.
fn levels(agent: &str) -> usize {
    agent.split('/').count()
}

/// A verified record and its place in the log.
#[derive(Debug, Clone, PartialEq)]
pub struct LoggedRecord {
    pub record: AuditRecord,
    pub context: RecordContext,
}

impl LoggedRecord {
    pub fn event(&self) -> &AuditEvent {
        &self.record.body.event
    }

    pub fn sequence(&self) -> u64 {
        self.record.body.sequence
    }

    pub fn timestamp_ms(&self) -> u64 {
        self.record.body.daemon_timestamp_unix_ms
    }
}

/// What verification found for one log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integrity {
    /// Every check passed and the log ends in a final signed checkpoint.
    Closed,
    /// Every check passed, but there is no final checkpoint: the log is
    /// still being written, its writer was killed, or its tail was removed.
    /// `unsigned` records follow the last signed checkpoint.
    Open {
        unsigned: u64,
        /// The file ends in a line without a line ending that does not
        /// verify: a write in progress, or a cut-off tail.
        incomplete_line: bool,
    },
    /// The file holds no entries.
    Empty,
    /// A check failed on `line`. Nothing from that line on is shown.
    Failed {
        line: usize,
        error: String,
        unread_lines: usize,
    },
}

impl Integrity {
    pub fn health(&self) -> Health {
        match self {
            Self::Closed => Health::Verified,
            Self::Open { .. } | Self::Empty => Health::Open,
            Self::Failed { .. } => Health::Failed,
        }
    }
}

/// How a log compares with the checkpoint index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexStatus {
    /// No index was read.
    NotChecked,
    /// The log's last checkpoint is the index's latest for the session.
    Matches,
    /// Neither the log nor the index holds a checkpoint for the session yet.
    NoCheckpoints,
    Disagrees(String),
}

/// The worst of several findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Verified,
    Open,
    Failed,
}

impl Health {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Open => "open",
            Self::Failed => "FAILED",
        }
    }
}

/// Which program wrote a log, as far as its records show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `xshelld`: one log for each xshell session it hosts.
    Daemon,
    /// The `xshell` CLI: its startup, control commands and attachments.
    Cli,
    /// Neither, such as a probe of the audit service.
    Other,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Self::Daemon => "xshelld",
            Self::Cli => "cli",
            Self::Other => "other",
        }
    }
}

/// One session log, verified.
#[derive(Debug, Clone)]
pub struct LogView {
    pub path: PathBuf,
    /// The audit session, from the file's name.
    pub audit_session: String,
    pub records: Vec<LoggedRecord>,
    pub checkpoints: Vec<AuditCheckpoint>,
    pub format_version: Option<u32>,
    pub integrity: Integrity,
    pub index: IndexStatus,
}

impl LogView {
    /// Read and verify a log. A log that cannot be read or does not verify
    /// is returned with what was verified before the failure.
    pub fn read(path: &Path, key: &TrustedKey, index: Option<&CheckpointIndex>) -> Self {
        let audit_session = crate::verify::session_id_from_path(path).unwrap_or_default();
        let mut view = Self {
            path: path.to_owned(),
            audit_session,
            records: Vec::new(),
            checkpoints: Vec::new(),
            format_version: None,
            integrity: Integrity::Empty,
            index: IndexStatus::NotChecked,
        };
        let contents = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                view.integrity = Integrity::Failed {
                    line: 0,
                    error: format!("cannot read the log: {error}"),
                    unread_lines: 0,
                };
                return view;
            }
        };
        let ends_with_newline = contents.last() == Some(&b'\n');
        let lines: Vec<&[u8]> = contents
            .strip_suffix(b"\n")
            .unwrap_or(&contents)
            .split(|byte| *byte == b'\n')
            .collect();
        let lines: &[&[u8]] = if contents.is_empty() { &[] } else { &lines };

        let mut verifier = LogVerifier::new(key.clone());
        let mut tracker = ContextTracker::default();
        let mut failure = None;
        let mut incomplete_line = false;
        for (position, line) in lines.iter().enumerate() {
            let last = position + 1 == lines.len();
            let checked = std::str::from_utf8(line)
                .context("the line is not UTF-8")
                .and_then(|line| verifier.push_line(line));
            match checked {
                Ok(VerifiedEntry::Record(record)) => {
                    let context = tracker.observe(&record.body.event);
                    view.records.push(LoggedRecord { record, context });
                }
                Ok(VerifiedEntry::Checkpoint(checkpoint)) => view.checkpoints.push(checkpoint),
                Err(_) if last && !ends_with_newline => incomplete_line = true,
                Err(error) => {
                    failure = Some(Integrity::Failed {
                        line: position + 1,
                        error: format!("{error:#}"),
                        unread_lines: lines.len() - position - 1,
                    });
                    break;
                }
            }
        }
        view.adopt_leading_records();
        view.format_version = view
            .records
            .first()
            .map(|entry| entry.record.body.format_version);

        let signed = view.signed_records();
        let records = view.records.len() as u64;
        view.integrity = match failure {
            Some(failure) => failure,
            None if records == 0 && view.checkpoints.is_empty() && !incomplete_line => {
                Integrity::Empty
            }
            None => match view
                .records
                .first()
                .map(|entry| &entry.record.body.session_id)
                .or(view.checkpoints.first().map(|first| &first.body.session_id))
            {
                Some(held) if held != &view.audit_session => Integrity::Failed {
                    line: 1,
                    error: format!(
                        "the log holds audit session {held}, not the {} its name gives",
                        view.audit_session
                    ),
                    unread_lines: 0,
                },
                _ if view.is_final() && !incomplete_line => Integrity::Closed,
                _ => Integrity::Open {
                    unsigned: records - signed,
                    incomplete_line,
                },
            },
        };
        if let Some(index) = index
            && !matches!(view.integrity, Integrity::Failed { .. })
        {
            let last = view.checkpoints.last().map(|checkpoint| {
                (
                    checkpoint.body.checkpoint_sequence,
                    checkpoint.checkpoint_hash.clone(),
                )
            });
            view.index = if last.is_none() && !index.contains(&view.audit_session) {
                IndexStatus::NoCheckpoints
            } else {
                match index.check(&view.audit_session, last.as_ref()) {
                    Ok(()) => IndexStatus::Matches,
                    Err(error) => IndexStatus::Disagrees(format!("{error:#}")),
                }
            };
        }
        view
    }

    /// Records before a log's first attach record belong to the session it
    /// then attaches to: a CLI records its startup before it attaches.
    fn adopt_leading_records(&mut self) {
        let Some(first) = self
            .records
            .iter()
            .find_map(|entry| entry.context.session.clone())
        else {
            return;
        };
        for entry in &mut self.records {
            if entry.context.session.is_some() {
                break;
            }
            entry.context.session = Some(first.clone());
        }
    }

    /// Records the last signed checkpoint covers.
    pub fn signed_records(&self) -> u64 {
        self.checkpoints
            .last()
            .map_or(0, |checkpoint| checkpoint.body.sequence)
    }

    pub fn is_final(&self) -> bool {
        self.checkpoints
            .last()
            .is_some_and(|checkpoint| checkpoint.body.final_checkpoint)
    }

    /// The first checkpoint whose signature covers the record.
    pub fn signing_checkpoint(&self, sequence: u64) -> Option<&AuditCheckpoint> {
        self.checkpoints
            .iter()
            .find(|checkpoint| checkpoint.body.sequence >= sequence)
    }

    pub fn origin(&self) -> Origin {
        match self.records.first().map(LoggedRecord::event) {
            Some(AuditEvent::LogicalSessionAttached {
                terminal_stream: Some(_),
                ..
            }) => Origin::Daemon,
            Some(AuditEvent::SessionStarted { .. }) => Origin::Cli,
            _ if self
                .records
                .iter()
                .any(|entry| matches!(entry.event(), AuditEvent::SessionStarted { .. })) =>
            {
                Origin::Cli
            }
            Some(AuditEvent::LogicalSessionAttached { .. }) => Origin::Daemon,
            _ => Origin::Other,
        }
    }

    /// The log's health, counting a disagreement with the index.
    pub fn health(&self) -> Health {
        match self.index {
            IndexStatus::Disagrees(_) => Health::Failed,
            _ => self.integrity.health(),
        }
    }

    /// The audit session's first eight characters, as references use them.
    pub fn short_id(&self) -> &str {
        short(&self.audit_session)
    }
}

/// The first eight characters of an identifier.
pub fn short(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end])
}

/// What a session is known by.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SessionKey {
    /// An xshell session, by its ID.
    Xshell(String),
    /// A log that names no xshell session, by its audit session.
    Audit(String),
}

impl SessionKey {
    pub fn id(&self) -> &str {
        match self {
            Self::Xshell(id) | Self::Audit(id) => id,
        }
    }
}

/// One row of the session list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub key: SessionKey,
    pub name: String,
    pub host: String,
    pub user: String,
    /// Indexes into `AuditView::logs` of every log holding its records.
    pub logs: Vec<usize>,
    pub first_ms: u64,
    pub last_ms: u64,
    pub records: u64,
    pub turns: u64,
    /// Turns that finished `failed` or `cancelled`.
    pub unfinished_turns: u64,
    pub errors: u64,
    /// Tokens every recorded response reported, cached input included.
    pub tokens: u64,
    pub health: Health,
    /// A log with no xshell session and no CLI startup: a service probe.
    pub incidental: bool,
}

/// A record in the merged flow.
#[derive(Debug, Clone, Copy)]
pub struct FlowEvent<'a> {
    pub log: &'a LogView,
    pub entry: &'a LoggedRecord,
    /// A signed checkpoint covers the record.
    pub signed: bool,
}

impl FlowEvent<'_> {
    /// `<audit session prefix>:<sequence>`, which `resolve` reads back.
    pub fn reference(&self) -> String {
        format!("{}:{}", self.log.short_id(), self.entry.sequence())
    }
}

/// Which records of a flow to keep.
#[derive(Debug, Clone, Default)]
pub struct FlowFilter {
    /// Event types to keep; empty keeps every type.
    pub types: Vec<String>,
    /// A turn ID or its prefix.
    pub turn: Option<String>,
    /// Text the record's JSON must contain, whatever its case.
    pub grep: Option<String>,
    /// Keep only records of something going wrong.
    pub problems: bool,
}

impl FlowFilter {
    pub fn matches(&self, entry: &LoggedRecord) -> bool {
        let event = entry.event();
        if !self.types.is_empty() && !self.types.iter().any(|kind| kind == event.kind()) {
            return false;
        }
        if let Some(turn) = &self.turn
            && !entry
                .context
                .turn
                .as_deref()
                .is_some_and(|id| id.starts_with(turn.as_str()))
        {
            return false;
        }
        if self.problems && !is_problem(event) {
            return false;
        }
        if let Some(text) = &self.grep {
            let encoded = serde_json::to_string(event).unwrap_or_default();
            if !encoded.to_lowercase().contains(&text.to_lowercase()) {
                return false;
            }
        }
        true
    }
}

/// The record reports something that did not go as asked: an error, a turn
/// or subagent that did not complete, a call that was not approved, a
/// response that was cut off.
pub fn is_problem(event: &AuditEvent) -> bool {
    match event {
        AuditEvent::AgentError { .. } => true,
        AuditEvent::TurnFinished { outcome, .. } | AuditEvent::SubagentFinished { outcome, .. } => {
            outcome != "completed"
        }
        AuditEvent::ToolDecision { decision, .. } => decision != "approve",
        AuditEvent::AgentResponse { partial, .. } => *partial,
        AuditEvent::TerminalStream { dropped_bytes, .. } => *dropped_bytes > 0,
        _ => false,
    }
}

/// Every log of an audit directory, verified.
#[derive(Debug, Clone)]
pub struct AuditView {
    pub logs: Vec<LogView>,
    /// Whether a checkpoint index was read, and why not if it could not be.
    pub index: IndexRead,
    /// Sessions the index holds checkpoints for that have no log.
    pub missing_logs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexRead {
    /// The directory has no `checkpoints.jsonl`.
    Absent,
    Read,
    Unusable(String),
}

impl AuditView {
    pub fn load(directory: &AuditDirectory, key: &TrustedKey) -> Result<Self> {
        let index_path = directory.index_path();
        let (index, read) = if index_path.exists() {
            match CheckpointIndex::load(&index_path, key) {
                Ok(index) => (Some(index), IndexRead::Read),
                Err(error) => (None, IndexRead::Unusable(format!("{error:#}"))),
            }
        } else {
            (None, IndexRead::Absent)
        };
        let logs: Vec<LogView> = directory
            .log_paths()?
            .iter()
            .map(|path| LogView::read(path, key, index.as_ref()))
            .collect();
        let present: HashSet<&str> = logs.iter().map(|log| log.audit_session.as_str()).collect();
        let mut missing_logs: Vec<String> = index
            .iter()
            .flat_map(CheckpointIndex::sessions)
            .filter(|session| !present.contains(session))
            .map(str::to_owned)
            .collect();
        missing_logs.sort();
        Ok(Self {
            logs,
            index: read,
            missing_logs,
        })
    }

    /// The worst finding in the directory.
    pub fn health(&self) -> Health {
        let logs = self
            .logs
            .iter()
            .map(LogView::health)
            .max()
            .unwrap_or(Health::Verified);
        if !self.missing_logs.is_empty() || matches!(self.index, IndexRead::Unusable(_)) {
            Health::Failed
        } else {
            logs
        }
    }

    /// Every session, oldest first.
    pub fn sessions(&self) -> Vec<SessionSummary> {
        let mut sessions: BTreeMap<SessionKey, SessionSummary> = BTreeMap::new();
        for (position, log) in self.logs.iter().enumerate() {
            if log.records.is_empty() {
                let summary = sessions
                    .entry(SessionKey::Audit(log.audit_session.clone()))
                    .or_insert_with(|| empty_summary(SessionKey::Audit(log.audit_session.clone())));
                summary.logs.push(position);
                summary.health = summary.health.max(log.health());
                summary.incidental = true;
                continue;
            }
            let standalone = SessionKey::Audit(log.audit_session.clone());
            for entry in &log.records {
                let key = entry.context.session.as_ref().map_or_else(
                    || standalone.clone(),
                    |session| SessionKey::Xshell(session.id.clone()),
                );
                let summary = sessions
                    .entry(key.clone())
                    .or_insert_with(|| empty_summary(key));
                if summary.logs.last() != Some(&position) {
                    summary.logs.push(position);
                    summary.health = summary.health.max(log.health());
                }
                summary.records += 1;
                let at = entry.timestamp_ms();
                summary.first_ms = if summary.records == 1 {
                    at
                } else {
                    summary.first_ms.min(at)
                };
                summary.last_ms = summary.last_ms.max(at);
                if let Some(session) = &entry.context.session {
                    summary.name.clone_from(&session.name);
                }
                match entry.event() {
                    AuditEvent::LogicalSessionAttached {
                        host_alias, user, ..
                    } => {
                        summary.host.clone_from(host_alias);
                        summary.user.clone_from(user);
                    }
                    AuditEvent::TurnFinished { outcome, .. } => {
                        summary.turns += 1;
                        if outcome != "completed" {
                            summary.unfinished_turns += 1;
                        }
                    }
                    AuditEvent::AgentError { .. } => summary.errors += 1,
                    AuditEvent::AgentResponse {
                        usage: Some(usage), ..
                    } => {
                        summary.tokens +=
                            usage.input + usage.output + usage.cache_read + usage.cache_write;
                    }
                    _ => {}
                }
            }
            if let Some(summary) = sessions.get_mut(&standalone) {
                summary.incidental = log.origin() == Origin::Other;
            }
        }
        let mut sessions: Vec<SessionSummary> = sessions.into_values().collect();
        sessions.sort_by(|a, b| a.first_ms.cmp(&b.first_ms).then_with(|| a.key.cmp(&b.key)));
        sessions
    }

    /// The session a selector names: an xshell session ID or its prefix, a
    /// session name, or an audit session ID or its prefix.
    pub fn select(&self, selector: &str) -> Result<SessionKey> {
        if selector.is_empty() {
            bail!("an empty session selector");
        }
        let sessions = self.sessions();
        let mut matches: Vec<&SessionSummary> = sessions
            .iter()
            .filter(|session| match &session.key {
                SessionKey::Xshell(id) => id.starts_with(selector) || session.name == selector,
                SessionKey::Audit(_) => false,
            })
            .collect();
        if matches.is_empty() {
            let logs: Vec<&LogView> = self
                .logs
                .iter()
                .filter(|log| log.audit_session.starts_with(selector))
                .collect();
            return match logs.as_slice() {
                [] => bail!("no session matches {selector:?}"),
                [log] => Ok(SessionKey::Audit(log.audit_session.clone())),
                several => bail!(
                    "{selector:?} matches {} audit sessions: {}",
                    several.len(),
                    several
                        .iter()
                        .map(|log| log.audit_session.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
        }
        if matches.len() > 1 {
            matches.sort_by_key(|session| session.first_ms);
            bail!(
                "{selector:?} matches {} sessions; name one by ID: {}",
                matches.len(),
                matches
                    .iter()
                    .map(|session| format!("{} ({})", session.key.id(), session.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Ok(matches[0].key.clone())
    }

    /// The records of one session, or of every session, in time order.
    ///
    /// Records of one log keep their order. Across logs they are merged by
    /// the audit service's timestamp, which one clock assigned to all of them.
    pub fn flow(&self, session: Option<&SessionKey>, filter: &FlowFilter) -> Vec<FlowEvent<'_>> {
        let mut streams: Vec<std::iter::Peekable<_>> = self
            .logs
            .iter()
            .map(|log| {
                let signed = log.signed_records();
                log.records
                    .iter()
                    .filter(move |entry| match session {
                        None => true,
                        Some(SessionKey::Audit(id)) => &log.audit_session == id,
                        Some(SessionKey::Xshell(id)) => entry
                            .context
                            .session
                            .as_ref()
                            .is_some_and(|session| &session.id == id),
                    })
                    .map(move |entry| FlowEvent {
                        log,
                        entry,
                        signed: entry.sequence() <= signed,
                    })
                    .peekable()
            })
            .collect();
        let mut flow = Vec::new();
        loop {
            let next = streams
                .iter_mut()
                .enumerate()
                .filter_map(|(position, stream)| {
                    stream
                        .peek()
                        .map(|event| (event.entry.timestamp_ms(), position))
                })
                .min();
            let Some((_, position)) = next else {
                break;
            };
            let event = streams[position].next().expect("peeked");
            if filter.matches(event.entry) {
                flow.push(event);
            }
        }
        flow
    }

    /// The record `<audit session prefix>:<sequence>` names.
    pub fn resolve(&self, reference: &str) -> Result<FlowEvent<'_>> {
        let (prefix, sequence) = reference
            .rsplit_once(':')
            .with_context(|| format!("{reference:?} is not <audit session>:<sequence>"))?;
        let sequence: u64 = sequence
            .parse()
            .with_context(|| format!("{sequence:?} is not a record sequence number"))?;
        let logs: Vec<&LogView> = self
            .logs
            .iter()
            .filter(|log| !prefix.is_empty() && log.audit_session.starts_with(prefix))
            .collect();
        let log = match logs.as_slice() {
            [] => bail!("no audit session starts with {prefix:?}"),
            [log] => *log,
            several => bail!(
                "{prefix:?} matches {} audit sessions; give more of the ID",
                several.len()
            ),
        };
        let entry = log
            .records
            .iter()
            .find(|entry| entry.sequence() == sequence)
            .with_context(|| match &log.integrity {
                Integrity::Failed { line, .. } => format!(
                    "audit session {} has no verified record {sequence}: verification failed on \
                     line {line}",
                    log.audit_session
                ),
                _ => format!(
                    "audit session {} has no record {sequence} (it holds {})",
                    log.audit_session,
                    log.records.len()
                ),
            })?;
        Ok(FlowEvent {
            log,
            entry,
            signed: sequence <= log.signed_records(),
        })
    }

    /// Other records about the same tool call or the same turn's boundaries.
    pub fn related<'a>(&'a self, event: &FlowEvent<'a>) -> Vec<FlowEvent<'a>> {
        let call = call_id(event.entry.event());
        let signed = event.log.signed_records();
        event
            .log
            .records
            .iter()
            .filter(|other| other.sequence() != event.entry.sequence())
            .filter(|other| match (call, call_id(other.event())) {
                (Some(call), Some(other)) => call == other,
                _ => false,
            })
            .map(|entry| FlowEvent {
                log: event.log,
                entry,
                signed: entry.sequence() <= signed,
            })
            .collect()
    }
}

fn call_id(event: &AuditEvent) -> Option<&str> {
    match event {
        AuditEvent::ToolRequested { call_id, .. }
        | AuditEvent::ToolDecision { call_id, .. }
        | AuditEvent::ToolResult { call_id, .. } => Some(call_id),
        _ => None,
    }
}

fn empty_summary(key: SessionKey) -> SessionSummary {
    SessionSummary {
        key,
        name: String::new(),
        host: String::new(),
        user: String::new(),
        logs: Vec::new(),
        first_ms: 0,
        last_ms: 0,
        records: 0,
        turns: 0,
        unfinished_turns: 0,
        errors: 0,
        tokens: 0,
        health: Health::Verified,
        incidental: false,
    }
}

/// Something a followed directory produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Followed {
    Record {
        audit_session: String,
        entry: LoggedRecord,
    },
    Checkpoint {
        audit_session: String,
        checkpoint: AuditCheckpoint,
    },
    /// A log stopped verifying. It is not followed further.
    Failure {
        audit_session: String,
        path: PathBuf,
        error: String,
    },
}

impl Followed {
    pub fn timestamp_ms(&self) -> Option<u64> {
        match self {
            Self::Record { entry, .. } => Some(entry.timestamp_ms()),
            Self::Checkpoint { checkpoint, .. } => Some(checkpoint.body.daemon_timestamp_unix_ms),
            Self::Failure { .. } => None,
        }
    }
}

struct FollowedLog {
    audit_session: String,
    file: File,
    inode: u64,
    offset: u64,
    /// Bytes read after the last line ending.
    pending: Vec<u8>,
    verifier: LogVerifier,
    tracker: ContextTracker,
    failed: bool,
}

/// Follows every log of an audit directory, verifying each line as it is
/// appended. The first `poll` returns what the logs already hold.
pub struct Follower {
    directory: AuditDirectory,
    key: TrustedKey,
    logs: HashMap<PathBuf, FollowedLog>,
}

impl Follower {
    pub fn new(directory: AuditDirectory, key: TrustedKey) -> Self {
        Self {
            directory,
            key,
            logs: HashMap::new(),
        }
    }

    /// Everything appended since the last call, in time order. A log that
    /// shrank, was replaced or removed, or holds a line that does not verify
    /// is reported once and then left alone.
    pub fn poll(&mut self) -> Result<Vec<Followed>> {
        let mut found = Vec::new();
        for path in self.directory.log_paths()? {
            if self.logs.contains_key(&path) {
                continue;
            }
            // A log that cannot be opened yet is picked up by a later poll.
            let Ok(file) = File::open(&path) else {
                continue;
            };
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            self.logs.insert(
                path.clone(),
                FollowedLog {
                    audit_session: crate::verify::session_id_from_path(&path).unwrap_or_default(),
                    file,
                    inode: metadata.ino(),
                    offset: 0,
                    pending: Vec::new(),
                    verifier: LogVerifier::new(self.key.clone()),
                    tracker: ContextTracker::default(),
                    failed: false,
                },
            );
        }
        let mut paths: Vec<PathBuf> = self.logs.keys().cloned().collect();
        paths.sort();
        for path in paths {
            let log = self.logs.get_mut(&path).expect("listed");
            if log.failed {
                continue;
            }
            if let Err(error) = log.read_appended(&path, &mut found) {
                log.failed = true;
                found.push(Followed::Failure {
                    audit_session: log.audit_session.clone(),
                    path: path.clone(),
                    error: format!("{error:#}"),
                });
            }
        }
        // A stable sort: entries of one log stay in order, and a failure
        // stays after what its log produced before it.
        let mut last = 0;
        let mut keyed: Vec<(u64, Followed)> = found
            .into_iter()
            .map(|item| {
                last = item.timestamp_ms().unwrap_or(last);
                (last, item)
            })
            .collect();
        keyed.sort_by_key(|(at, _)| *at);
        Ok(keyed.into_iter().map(|(_, item)| item).collect())
    }
}

impl FollowedLog {
    fn read_appended(&mut self, path: &Path, found: &mut Vec<Followed>) -> Result<()> {
        let on_disk = fs::metadata(path).map_err(|error| {
            anyhow::anyhow!("the log can no longer be read ({error}): it was removed or replaced")
        })?;
        if on_disk.ino() != self.inode {
            bail!("the log was replaced by another file");
        }
        if on_disk.len() < self.offset {
            bail!(
                "the log shrank from {} to {} bytes: it was truncated or replaced",
                self.offset,
                on_disk.len()
            );
        }
        self.file.seek(SeekFrom::Start(self.offset))?;
        let mut appended = Vec::new();
        self.file.read_to_end(&mut appended)?;
        self.offset += appended.len() as u64;
        self.pending.extend_from_slice(&appended);
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = std::str::from_utf8(&line[..end]).context("a line is not UTF-8")?;
            match self.verifier.push_line(line)? {
                VerifiedEntry::Record(record) => {
                    if record.body.session_id != self.audit_session {
                        bail!(
                            "the log holds audit session {}, not the {} its name gives",
                            record.body.session_id,
                            self.audit_session
                        );
                    }
                    let context = self.tracker.observe(&record.body.event);
                    found.push(Followed::Record {
                        audit_session: self.audit_session.clone(),
                        entry: LoggedRecord { record, context },
                    });
                }
                VerifiedEntry::Checkpoint(checkpoint) => {
                    if checkpoint.body.session_id != self.audit_session {
                        bail!(
                            "the log holds audit session {}, not the {} its name gives",
                            checkpoint.body.session_id,
                            self.audit_session
                        );
                    }
                    found.push(Followed::Checkpoint {
                        audit_session: self.audit_session.clone(),
                        checkpoint,
                    });
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::{AuditLogWriter, SigningIdentity};
    use serde_json::Value;
    use std::io::Write;
    use std::thread::sleep;
    use std::time::Duration;
    use tempfile::TempDir;

    const SESSION: &str = "5e55104a-0000-4000-8000-000000000001";

    struct Fixture {
        _temp: TempDir,
        directory: AuditDirectory,
        key: TrustedKey,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            SigningIdentity::load_or_create(temp.path()).unwrap();
            let directory = AuditDirectory::new(temp.path());
            Self {
                key: TrustedKey::load(&directory.public_key()).unwrap(),
                directory,
                _temp: temp,
            }
        }

        fn writer(&self, interval: u64) -> AuditLogWriter {
            let identity = SigningIdentity::load_or_create(self.directory.root()).unwrap();
            AuditLogWriter::create(self.directory.root(), identity, 501, interval).unwrap()
        }

        fn view(&self) -> AuditView {
            AuditView::load(&self.directory, &self.key).unwrap()
        }

        /// A daemon's log of one failed turn in `SESSION`, closed.
        fn daemon_log(&self) -> (String, PathBuf) {
            let mut writer = self.writer(4);
            for event in daemon_events() {
                writer.append(event).unwrap();
            }
            let id = writer.session_id().to_owned();
            let path = writer.path().to_owned();
            writer.close().unwrap();
            (id, path)
        }
    }

    fn attached(action: &str, terminal_stream: Option<bool>) -> AuditEvent {
        AuditEvent::LogicalSessionAttached {
            action: action.into(),
            session_id: SESSION.into(),
            name: "bracket".into(),
            host_id: "host".into(),
            host_alias: "bench".into(),
            user: "rich".into(),
            terminal_stream,
        }
    }

    fn input(route: &str, text: &str) -> AuditEvent {
        AuditEvent::Input {
            route: route.into(),
            text: text.into(),
            images: Vec::new(),
        }
    }

    fn daemon_events() -> Vec<AuditEvent> {
        vec![
            attached("xshelld_execution", Some(false)),
            input("agent", "Model the bracket"),
            AuditEvent::TurnStarted {
                turn_id: "7u2n-one".into(),
                approval: "auto".into(),
                requested_approval: None,
                limits: serde_json::json!({"tool_calls": 8}),
                requested_limits: None,
                base_policy: None,
                overlay_policy: None,
                provided_tools: None,
                offered_tools: None,
                skills: None,
            },
            AuditEvent::ToolRequested {
                call_id: "call-1".into(),
                name: "run_shell".into(),
                arguments: serde_json::json!({"command": "ls"}),
            },
            AuditEvent::ToolDecision {
                call_id: "call-1".into(),
                decision: "approve".into(),
                basis: None,
                approval: None,
            },
            AuditEvent::ToolResult {
                call_id: "call-1".into(),
                name: "run_shell".into(),
                result: "exit status: 0".into(),
                outcome: None,
                images: Vec::new(),
            },
            AuditEvent::AgentError {
                message: "the request to the agent endpoint Timed Out".into(),
            },
            AuditEvent::TurnFinished {
                turn_id: "7u2n-one".into(),
                outcome: "failed".into(),
                reason: None,
                usage: None,
            },
            AuditEvent::SessionEnded {
                reason: "xshelld shutdown".into(),
            },
        ]
    }

    fn kinds(flow: &[FlowEvent<'_>]) -> Vec<&'static str> {
        flow.iter()
            .map(|event| event.entry.event().kind())
            .collect()
    }

    #[test]
    fn a_directory_is_verified_and_grouped_by_xshell_session() {
        let fixture = Fixture::new();
        // The CLI starts, attaches, and stays open; the daemon's log for the
        // same session is written after it and closed.
        let mut cli = fixture.writer(16);
        cli.append(AuditEvent::SessionStarted {
            client_version: "0.2.0".into(),
            cwd: "/work".into(),
            model_profile: "p".into(),
            provider: "Anthropic".into(),
            model: "m".into(),
            endpoint: "e".into(),
            system_prompt: "s".into(),
            approval: "auto".into(),
        })
        .unwrap();
        cli.append(attached("startup", None)).unwrap();
        sleep(Duration::from_millis(3));
        let (daemon_id, _) = fixture.daemon_log();
        sleep(Duration::from_millis(3));
        cli.append(input("control", "//exit")).unwrap();
        // A probe: a log that names no session.
        let mut probe = fixture.writer(16);
        probe
            .append(AuditEvent::SessionEnded {
                reason: "xshelld audit probe".into(),
            })
            .unwrap();
        probe.close().unwrap();

        let view = fixture.view();
        assert_eq!(view.logs.len(), 3);
        assert_eq!(
            view.health(),
            Health::Open,
            "the CLI's log has no final checkpoint"
        );
        assert!(view.missing_logs.is_empty());
        assert_eq!(view.index, IndexRead::Read);

        let sessions = view.sessions();
        assert_eq!(sessions.len(), 2);
        let session = sessions
            .iter()
            .find(|session| session.key == SessionKey::Xshell(SESSION.into()))
            .unwrap();
        assert_eq!(session.name, "bracket");
        assert_eq!(
            (session.host.as_str(), session.user.as_str()),
            ("bench", "rich")
        );
        assert_eq!(session.logs.len(), 2);
        assert_eq!(session.records, 12);
        assert_eq!(
            (session.turns, session.unfinished_turns, session.errors),
            (1, 1, 1)
        );
        assert_eq!(session.health, Health::Open);
        assert!(!session.incidental);
        let probe = sessions.iter().find(|session| session.incidental).unwrap();
        assert!(matches!(probe.key, SessionKey::Audit(_)));
        assert_eq!(probe.health, Health::Verified);

        // By name, by ID prefix, and by the daemon's audit session.
        let key = view.select("bracket").unwrap();
        assert_eq!(key, SessionKey::Xshell(SESSION.into()));
        assert_eq!(view.select("5e55").unwrap(), key);
        assert_eq!(
            view.select(short(&daemon_id)).unwrap(),
            SessionKey::Audit(daemon_id.clone())
        );
        assert!(view.select("nothing-like-this").is_err());

        // The CLI's startup is adopted by the session it then attaches to,
        // and the two logs are merged in time order.
        let flow = view.flow(Some(&key), &FlowFilter::default());
        assert_eq!(
            kinds(&flow),
            [
                "session_started",
                "logical_session_attached",
                "logical_session_attached",
                "input",
                "turn_started",
                "tool_requested",
                "tool_decision",
                "tool_result",
                "agent_error",
                "turn_finished",
                "session_ended",
                "input",
            ]
        );
        let depths: Vec<usize> = flow.iter().map(|event| event.entry.context.depth).collect();
        assert_eq!(depths, [0, 0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 0]);
        assert!(flow[2..11].iter().all(|event| event.signed));
        assert!(
            !flow[0].signed && !flow[11].signed,
            "the open log has no checkpoint"
        );
        assert_eq!(view.flow(None, &FlowFilter::default()).len(), 13);

        // A reference names one record; its tool call's other records relate.
        let request = &flow[5];
        let resolved = view.resolve(&request.reference()).unwrap();
        assert_eq!(resolved.entry, request.entry);
        assert_eq!(resolved.entry.context.turn.as_deref(), Some("7u2n-one"));
        assert_eq!(
            kinds(&view.related(&resolved)),
            ["tool_decision", "tool_result"]
        );
        assert!(view.resolve(&format!("{}:99", short(&daemon_id))).is_err());
        assert!(view.resolve("no-colon").is_err());
        assert_eq!(resolved.log.signing_checkpoint(4).unwrap().body.sequence, 4);
    }

    #[test]
    fn filters_select_by_type_turn_text_and_trouble() {
        let fixture = Fixture::new();
        fixture.daemon_log();
        let view = fixture.view();
        let flow = |filter: FlowFilter| kinds(&view.flow(None, &filter));
        assert_eq!(
            flow(FlowFilter {
                types: vec!["tool_decision".into(), "input".into()],
                ..FlowFilter::default()
            }),
            ["input", "tool_decision"]
        );
        assert_eq!(
            flow(FlowFilter {
                turn: Some("7u2n".into()),
                ..FlowFilter::default()
            }),
            [
                "turn_started",
                "tool_requested",
                "tool_decision",
                "tool_result",
                "agent_error",
                "turn_finished"
            ]
        );
        assert_eq!(
            flow(FlowFilter {
                grep: Some("timed out".into()),
                ..FlowFilter::default()
            }),
            ["agent_error"]
        );
        assert_eq!(
            flow(FlowFilter {
                problems: true,
                ..FlowFilter::default()
            }),
            ["agent_error", "turn_finished"]
        );
    }

    #[test]
    fn a_changed_record_fails_its_log_and_nothing_after_it_is_shown() {
        let fixture = Fixture::new();
        let (_, path) = fixture.daemon_log();
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains(r#"{"command":"ls"}"#));
        fs::write(
            &path,
            contents.replace(r#"{"command":"ls"}"#, r#"{"command":"rm"}"#),
        )
        .unwrap();

        let view = fixture.view();
        let log = &view.logs[0];
        let Integrity::Failed {
            line,
            error,
            unread_lines,
        } = &log.integrity
        else {
            panic!("the log should fail: {:?}", log.integrity);
        };
        assert_eq!(*line, 4);
        assert!(error.contains("record hash mismatch"), "{error}");
        assert!(*unread_lines > 0);
        assert_eq!(log.records.len(), 3, "only records before the failure");
        assert_eq!(view.health(), Health::Failed);
        assert_eq!(view.sessions()[0].health, Health::Failed);
        let error = view.resolve(&format!("{}:5", log.short_id())).unwrap_err();
        assert!(format!("{error:#}").contains("verification failed on line 4"));
    }

    #[test]
    fn the_index_shows_a_removed_log_and_a_rolled_back_one() {
        let fixture = Fixture::new();
        let (removed, removed_path) = fixture.daemon_log();
        let (_, rolled_back) = fixture.daemon_log();
        fs::remove_file(removed_path).unwrap();
        // Cut the second log back to its first checkpoint: what is left
        // verifies on its own.
        let contents = fs::read_to_string(&rolled_back).unwrap();
        let kept: Vec<&str> = contents.lines().take(5).collect();
        assert!(kept[4].contains(r#""entry":"checkpoint""#));
        fs::write(&rolled_back, kept.join("\n") + "\n").unwrap();

        let view = fixture.view();
        assert_eq!(view.missing_logs, [removed]);
        let log = &view.logs[0];
        assert!(matches!(log.integrity, Integrity::Open { unsigned: 0, .. }));
        let IndexStatus::Disagrees(error) = &log.index else {
            panic!("the index should disagree: {:?}", log.index);
        };
        assert!(error.contains("truncated or rolled back"), "{error}");
        assert_eq!(log.health(), Health::Failed);
        assert_eq!(view.health(), Health::Failed);
    }

    #[test]
    fn a_log_under_another_name_fails() {
        let fixture = Fixture::new();
        let (_, path) = fixture.daemon_log();
        let renamed = path.with_file_name("0ther.jsonl");
        fs::rename(&path, &renamed).unwrap();
        let log = LogView::read(&renamed, &fixture.key, None);
        let Integrity::Failed { error, .. } = &log.integrity else {
            panic!("the log should fail: {:?}", log.integrity);
        };
        assert!(error.contains("not the 0ther its name gives"), "{error}");
    }

    #[test]
    fn a_line_still_being_written_leaves_the_log_open_not_failed() {
        let fixture = Fixture::new();
        let mut writer = fixture.writer(16);
        writer
            .append(attached("xshelld_execution", Some(false)))
            .unwrap();
        let path = writer.path().to_owned();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"entry":"record","body":{"format_ver"#)
            .unwrap();
        let log = LogView::read(&path, &fixture.key, None);
        assert_eq!(
            log.integrity,
            Integrity::Open {
                unsigned: 1,
                incomplete_line: true
            }
        );
        assert_eq!(log.records.len(), 1);
        // The same bytes with a line ending are a line, and a bad one.
        file.write_all(b"\n").unwrap();
        let log = LogView::read(&path, &fixture.key, None);
        assert!(matches!(log.integrity, Integrity::Failed { line: 2, .. }));

        let empty = path.with_file_name("empty.jsonl");
        fs::write(&empty, "").unwrap();
        assert_eq!(
            LogView::read(&empty, &fixture.key, None).integrity,
            Integrity::Empty
        );
    }

    fn records(items: &[Followed]) -> Vec<&'static str> {
        items
            .iter()
            .filter_map(|item| match item {
                Followed::Record { entry, .. } => Some(entry.event().kind()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_follower_yields_what_is_appended_and_stops_at_tampering() {
        let fixture = Fixture::new();
        let mut first = fixture.writer(2);
        first
            .append(attached("xshelld_execution", Some(false)))
            .unwrap();
        let mut follower = Follower::new(fixture.directory.clone(), fixture.key.clone());
        assert_eq!(
            records(&follower.poll().unwrap()),
            ["logical_session_attached"]
        );
        assert!(follower.poll().unwrap().is_empty(), "nothing new");

        // New records in a followed log, with their session and a checkpoint.
        first.append(input("agent", "hello")).unwrap();
        let items = follower.poll().unwrap();
        assert_eq!(records(&items), ["input"]);
        let Followed::Record { entry, .. } = &items[0] else {
            panic!("a record first");
        };
        assert_eq!(entry.context.session.as_ref().unwrap().name, "bracket");
        assert!(matches!(items[1], Followed::Checkpoint { .. }));

        // A log that starts after the follower did.
        let mut second = fixture.writer(16);
        second
            .append(AuditEvent::SessionEnded {
                reason: "probe".into(),
            })
            .unwrap();
        assert_eq!(records(&follower.poll().unwrap()), ["session_ended"]);

        // Half a line is held back until the rest arrives.
        let second_path = second.path().to_owned();
        drop(second);
        let mut raw = fs::OpenOptions::new()
            .append(true)
            .open(&second_path)
            .unwrap();
        raw.write_all(br#"{"entry":"rec"#).unwrap();
        assert!(follower.poll().unwrap().is_empty());
        raw.write_all(b"ord\"}\n").unwrap();
        let items = follower.poll().unwrap();
        let [Followed::Failure { error, path, .. }] = items.as_slice() else {
            panic!("a failure for the bad line: {items:?}");
        };
        assert_eq!(path, &second_path);
        assert!(error.contains("line 2"), "{error}");

        // A log that shrinks was cut or replaced; it is reported once.
        let first_path = first.path().to_owned();
        let contents = fs::read_to_string(&first_path).unwrap();
        fs::write(
            &first_path,
            contents.lines().next().unwrap().to_owned() + "\n",
        )
        .unwrap();
        let items = follower.poll().unwrap();
        let [Followed::Failure { error, .. }] = items.as_slice() else {
            panic!("a failure for the cut log: {items:?}");
        };
        assert!(error.contains("shrank"), "{error}");
        first.append(input("agent", "after")).unwrap();
        assert!(
            follower.poll().unwrap().is_empty(),
            "a failed log is left alone"
        );
    }

    #[test]
    fn records_are_placed_in_turns_and_subagents() {
        let mut tracker = ContextTracker::default();
        let turn = |id: &str| AuditEvent::TurnStarted {
            turn_id: id.into(),
            approval: "auto".into(),
            requested_approval: None,
            limits: Value::Null,
            requested_limits: None,
            base_policy: None,
            overlay_policy: None,
            provided_tools: None,
            offered_tools: None,
            skills: None,
        };
        let error = AuditEvent::AgentError {
            message: "m".into(),
        };
        assert_eq!(tracker.observe(&error), RecordContext::default());
        let started = tracker.observe(&turn("t1"));
        assert_eq!((started.turn.as_deref(), started.depth), (Some("t1"), 0));
        assert_eq!(tracker.observe(&error).depth, 1);
        let agent = AuditEvent::SubagentStarted {
            agent: "a".into(),
            task: "t".into(),
            tools: Vec::new(),
            model: None,
        };
        assert_eq!(tracker.observe(&agent).depth, 1);
        assert_eq!(tracker.observe(&error).depth, 2);
        let finished = AuditEvent::SubagentFinished {
            agent: "a".into(),
            outcome: "failed".into(),
            message: None,
        };
        assert_eq!(tracker.observe(&finished).depth, 1);
        // A turn that never recorded its end is closed by the next one.
        let next = tracker.observe(&turn("t2"));
        assert_eq!((next.turn.as_deref(), next.depth), (Some("t2"), 0));
        let end = tracker.observe(&AuditEvent::TurnFinished {
            turn_id: "t2".into(),
            outcome: "completed".into(),
            reason: None,
            usage: None,
        });
        assert_eq!((end.turn.as_deref(), end.depth), (Some("t2"), 0));
        assert_eq!(tracker.observe(&error), RecordContext::default());
    }

    #[test]
    fn records_of_subagents_that_run_at_once_are_placed_by_the_agent_they_name() {
        let mut tracker = ContextTracker::default();
        tracker.observe(&AuditEvent::TurnStarted {
            turn_id: "t".into(),
            approval: "auto".into(),
            requested_approval: None,
            limits: Value::Null,
            requested_limits: None,
            base_policy: None,
            overlay_policy: None,
            provided_tools: None,
            offered_tools: None,
            skills: None,
        });
        let started = |agent: &str| AuditEvent::SubagentStarted {
            agent: agent.into(),
            task: "t".into(),
            tools: Vec::new(),
            model: None,
        };
        let finished = |agent: &str| AuditEvent::SubagentFinished {
            agent: agent.into(),
            outcome: "completed".into(),
            message: None,
        };
        let response = |agent: Option<&str>| AuditEvent::AgentResponse {
            content: "c".into(),
            tool_call_count: 0,
            partial: false,
            reasoning: None,
            finish_reason: None,
            usage: None,
            agent: agent.map(str::to_owned),
        };
        let result = |call_id: &str| AuditEvent::ToolResult {
            call_id: call_id.into(),
            name: "list_directory".into(),
            result: "r".into(),
            outcome: None,
            images: Vec::new(),
        };
        assert_eq!(tracker.observe(&started("delegate-1")).depth, 1);
        assert_eq!(tracker.observe(&started("delegate-2")).depth, 1);
        assert_eq!(tracker.observe(&response(Some("delegate-1"))).depth, 2);
        assert_eq!(tracker.observe(&result("delegate-2/c1")).depth, 2);
        // The first to start finishes first; the other is still placed.
        assert_eq!(tracker.observe(&finished("delegate-1")).depth, 1);
        assert_eq!(tracker.observe(&result("delegate-2/c2")).depth, 2);
        assert_eq!(tracker.observe(&response(Some("delegate-2"))).depth, 2);
        assert_eq!(tracker.observe(&finished("delegate-2")).depth, 1);
        // The parent's results follow, at the turn's depth.
        assert_eq!(tracker.observe(&result("d1")).depth, 1);
        assert_eq!(tracker.observe(&response(None)).depth, 1);
    }
}
