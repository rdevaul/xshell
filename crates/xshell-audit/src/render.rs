//! Text for a terminal from verified audit records.
//!
//! Audit records hold whatever a model, a tool or a terminal produced. Every
//! string shown passes through `one_line` or `block`, which replace control
//! characters and bidirectional overrides, so a record cannot move the
//! cursor, recolor the screen or reorder the text around it.

use crate::explore::{
    FlowEvent, Health, IndexStatus, Integrity, LogView, LoggedRecord, SessionKey, SessionSummary,
    is_problem, short,
};
use crate::model::{AuditCheckpoint, AuditEvent, AuditTokenUsage};
use base64::Engine as _;
use serde_json::Value;
use std::fmt::Write as _;

/// How to draw: with or without color, in which time zone, how wide.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub color: bool,
    pub utc: bool,
    /// Columns a flow line may take. `None` never shortens a line.
    pub width: Option<usize>,
}

impl Style {
    fn paint(&self, code: &str, text: &str) -> String {
        if self.color && !text.is_empty() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint("2", text)
    }

    pub fn bad(&self, text: &str) -> String {
        self.paint("1;31", text)
    }

    pub fn warn(&self, text: &str) -> String {
        self.paint("33", text)
    }

    pub fn good(&self, text: &str) -> String {
        self.paint("32", text)
    }

    pub fn kind(&self, text: &str) -> String {
        self.paint("36", text)
    }

    pub fn health(&self, health: Health) -> String {
        match health {
            Health::Verified => self.good(health.label()),
            Health::Open => self.warn(health.label()),
            Health::Failed => self.bad(health.label()),
        }
    }
}

/// A calendar date and a time of day for a Unix time in milliseconds.
pub fn date_and_time(unix_ms: u64, utc: bool) -> (String, String) {
    let seconds = (unix_ms / 1000) as libc::time_t;
    // SAFETY: `tm` is plain data, for which all-zero bytes are a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers refer to live, properly aligned values owned by
    // this frame, and the `_r` functions write only through the second.
    let converted = unsafe {
        if utc {
            libc::gmtime_r(&seconds, &mut tm)
        } else {
            libc::localtime_r(&seconds, &mut tm)
        }
    };
    if converted.is_null() {
        return ("????-??-??".into(), format!("{unix_ms}ms"));
    }
    (
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        ),
        format!(
            "{:02}:{:02}:{:02}.{:03}",
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            unix_ms % 1000
        ),
    )
}

fn timestamp(unix_ms: u64, utc: bool) -> String {
    let (date, time) = date_and_time(unix_ms, utc);
    format!("{date} {time}{}", if utc { " UTC" } else { "" })
}

fn unsafe_to_show(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn push_escaped(out: &mut String, character: char) {
    let _ = match character {
        '\u{1b}' => write!(out, "\\e"),
        '\r' => write!(out, "\\r"),
        '\t' => write!(out, "\\t"),
        other => write!(out, "\\u{{{:x}}}", other as u32),
    };
}

/// `text` on one line of at most `max` characters, safe to print.
pub fn one_line(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (shown, character) in text.trim_end().chars().enumerate() {
        if shown >= max {
            out.push('…');
            break;
        }
        match character {
            '\n' => out.push('↵'),
            character if unsafe_to_show(character) => push_escaped(&mut out, character),
            character => out.push(character),
        }
    }
    out
}

/// `text` with its line breaks and tabs kept, safe to print.
pub fn block(text: &str) -> String {
    let mut out = String::new();
    for character in text.chars() {
        match character {
            '\n' | '\t' => out.push(character),
            character if unsafe_to_show(character) => push_escaped(&mut out, character),
            character => out.push(character),
        }
    }
    out
}

/// The name a flow shows for an event type. `--type` takes it or the type.
pub fn kind_label(kind: &str) -> &str {
    match kind {
        "logical_session_attached" => "attached",
        "logical_session_detached" => "detached",
        "working_directory_changed" => "cwd_changed",
        other => other,
    }
}

/// The event type a `--type` argument names.
pub fn kind_from_label(label: &str) -> &str {
    match label {
        "attached" => "logical_session_attached",
        "detached" => "logical_session_detached",
        "cwd_changed" => "working_directory_changed",
        other => other,
    }
}

fn tokens(usage: &AuditTokenUsage) -> String {
    let mut text = format!("tokens in {} out {}", usage.input, usage.output);
    if usage.cache_read > 0 || usage.cache_write > 0 {
        let _ = write!(text, " cache {}r/{}w", usage.cache_read, usage.cache_write);
    }
    text
}

/// `used/limit` for each limit of a turn's `usage` that reports its use.
fn turn_usage(usage: &Value) -> String {
    let Some(measures) = usage.as_object() else {
        return String::new();
    };
    measures
        .iter()
        .filter_map(|(name, measure)| {
            let used = measure.get("used")?.as_u64()?;
            Some(match measure.get("limit").and_then(Value::as_u64) {
                Some(limit) => format!("{name} {used}/{limit}"),
                None => format!("{name} {used}"),
            })
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One line saying what the event records. A record about a subagent
/// starts with its name.
pub fn summary(event: &AuditEvent) -> String {
    let text = event_summary(event);
    match event.agent() {
        Some(agent) => format!("[{}] {text}", one_line(agent, 40)),
        None => text,
    }
}

fn event_summary(event: &AuditEvent) -> String {
    const TEXT: usize = 160;
    match event {
        AuditEvent::SessionStarted {
            client_version,
            cwd,
            model_profile,
            provider,
            model,
            approval,
            ..
        } => format!(
            "xshell {} profile {} ({}: {}) approval={} cwd {}",
            one_line(client_version, 20),
            one_line(model_profile, 40),
            one_line(provider, 20),
            one_line(model, 60),
            one_line(approval, 40),
            one_line(cwd, 80)
        ),
        AuditEvent::LogicalSessionAttached {
            action,
            session_id,
            name,
            host_alias,
            user,
            terminal_stream,
            ..
        } => format!(
            "{} {} ({}) as {}@{}{}",
            one_line(action, 20),
            one_line(name, 40),
            short(session_id),
            one_line(user, 30),
            one_line(host_alias, 40),
            match terminal_stream {
                Some(true) => ", terminal stream captured",
                Some(false) => ", terminal stream not captured",
                None => "",
            }
        ),
        AuditEvent::LogicalSessionDetached {
            action,
            session_id,
            name,
        } => format!(
            "{} {} ({})",
            one_line(action, 20),
            one_line(name, 40),
            short(session_id)
        ),
        AuditEvent::Input {
            route,
            text,
            images,
        } => format!(
            "[{}] {}{}",
            one_line(route, 24),
            one_line(text, TEXT),
            match images.len() {
                0 => String::new(),
                1 => " (+1 image)".into(),
                count => format!(" (+{count} images)"),
            }
        ),
        AuditEvent::WorkingDirectoryChanged { cwd } => one_line(cwd, TEXT),
        AuditEvent::ModelSwitched { profile, model } => {
            format!("{} ({})", one_line(profile, 40), one_line(model, 60))
        }
        AuditEvent::AgentResponse {
            content,
            tool_call_count,
            partial,
            reasoning,
            finish_reason,
            usage,
            agent: _,
        } => {
            let mut notes = Vec::new();
            if *partial {
                notes.push("PARTIAL".to_owned());
            }
            if *tool_call_count > 0 {
                notes.push(format!("{tool_call_count} tool call(s)"));
            }
            if let Some(reason) = finish_reason {
                notes.push(format!("finish {}", one_line(reason, 20)));
            }
            if reasoning.is_some() {
                notes.push("reasoning".into());
            }
            if let Some(usage) = usage {
                notes.push(tokens(usage));
            }
            let content = if content.trim().is_empty() {
                "(no text)".to_owned()
            } else {
                format!("\"{}\"", one_line(content, 100))
            };
            format!("{content} [{}]", notes.join(", "))
        }
        AuditEvent::AutoContinued { reason, .. } => one_line(reason, TEXT),
        AuditEvent::AgentError { message } => one_line(message, 240),
        AuditEvent::ToolRequested {
            call_id,
            name,
            arguments,
        } => format!(
            "{} {} ({})",
            one_line(name, 40),
            one_line(&arguments.to_string(), TEXT),
            one_line(call_id, 40)
        ),
        AuditEvent::TurnStarted {
            turn_id,
            approval,
            requested_approval,
            base_policy,
            overlay_policy,
            offered_tools,
            skills,
            ..
        } => {
            let mut text = format!(
                "turn {} approval={}",
                short(turn_id),
                one_line(approval, 10)
            );
            if let Some(requested) = requested_approval {
                let _ = write!(text, " (asked for {})", one_line(requested, 10));
            }
            if let Some(policy) = base_policy {
                let _ = write!(text, " base policy {}", short(&policy.sha256));
            }
            if let Some(policy) = overlay_policy {
                let _ = write!(text, " overlay {}", short(&policy.sha256));
            }
            if let Some(tools) = offered_tools {
                let _ = write!(text, " offered {} tool(s)", tools.len());
            }
            if let Some(skills) = skills {
                let names: Vec<String> = skills
                    .iter()
                    .map(|skill| {
                        format!(
                            "{} {}",
                            one_line(&skill.name, 64),
                            short(&skill.manifest_sha256)
                        )
                    })
                    .collect();
                let _ = write!(text, " skills {}", names.join(", "));
            }
            text
        }
        AuditEvent::TurnContext {
            turn_id,
            provider,
            sha256,
            bytes,
        } => format!(
            "turn {} context from {}: {bytes} bytes, sha256 {}",
            short(turn_id),
            one_line(provider, 40),
            short(sha256)
        ),
        AuditEvent::TurnFinished {
            turn_id,
            outcome,
            reason,
            usage,
        } => {
            let mut text = format!("turn {} {}", short(turn_id), one_line(outcome, 20));
            if let Some(reason) = reason {
                let _ = write!(text, " ({})", one_line(reason, 60));
            }
            if let Some(usage) = usage {
                let used = turn_usage(usage);
                if !used.is_empty() {
                    let _ = write!(text, ": {}", one_line(&used, 200));
                }
            }
            text
        }
        AuditEvent::ToolDecision {
            call_id,
            decision,
            basis,
            approval,
        } => {
            let mut text = one_line(decision, 20);
            if let Some(basis) = basis {
                let _ = write!(text, " by {}", one_line(&basis.kind, 30));
                if let Some(policy) = &basis.policy {
                    let _ = write!(text, " in {} policy", one_line(policy, 10));
                }
                if let (Some(list), Some(entry)) = (&basis.list, &basis.entry) {
                    let _ = write!(text, " ({}: {})", one_line(list, 20), one_line(entry, 80));
                }
            }
            if let Some(approval) = approval {
                let _ = write!(text, ", answered by {}", one_line(&approval.approver, 30));
                if let Some(detail) = &approval.detail {
                    let _ = write!(text, " ({})", one_line(detail, 60));
                }
            }
            let _ = write!(text, " ({})", one_line(call_id, 40));
            text
        }
        AuditEvent::ToolResult {
            name,
            result,
            outcome,
            images,
            ..
        } => format!(
            "{}{} -> {}{} ({} bytes)",
            one_line(name, 40),
            // An ordinary result needs no label; any other outcome is said.
            match outcome.as_deref() {
                None | Some("ok") => String::new(),
                Some(other) => format!(" [{}]", one_line(other, 20)),
            },
            one_line(result, 120),
            if images.is_empty() {
                String::new()
            } else {
                format!(" +{} image(s)", images.len())
            },
            result.len()
        ),
        AuditEvent::ViewOperation { path, outcome, .. } => {
            format!("{} -> {}", one_line(path, 120), one_line(outcome, 60))
        }
        AuditEvent::ShellFinished {
            command, outcome, ..
        } => format!("$ {} -> {}", one_line(command, 120), one_line(outcome, 60)),
        AuditEvent::TerminalStream {
            command,
            direction,
            offset,
            data,
            dropped_bytes,
        } => format!(
            "{} {} at byte {offset}: {} base64 character(s){}",
            one_line(command, 60),
            one_line(direction, 10),
            data.len(),
            if *dropped_bytes > 0 {
                format!(", {dropped_bytes} byte(s) NOT RECORDED")
            } else {
                String::new()
            }
        ),
        AuditEvent::HistoryCompacted {
            compactor,
            messages_before,
            messages_after,
            bytes_before,
            bytes_after,
            turns_removed,
            kind,
            tokens_before,
            tokens_after,
            agent: _,
        } => {
            let mut text = format!(
                "by {}{}: {messages_before} -> {messages_after} messages, {bytes_before} -> \
                 {bytes_after} bytes, {turns_removed} turn(s) removed",
                one_line(compactor, 40),
                kind.as_ref()
                    .map(|kind| format!(" ({})", one_line(kind, 20)))
                    .unwrap_or_default()
            );
            if let (Some(before), Some(after)) = (tokens_before, tokens_after) {
                let _ = write!(text, ", {before} -> {after} tokens");
            }
            text
        }
        AuditEvent::CredentialRefreshed {
            profile, reason, ..
        } => {
            format!(
                "profile {} ({})",
                one_line(profile, 40),
                one_line(reason, 20)
            )
        }
        AuditEvent::SubagentStarted {
            agent,
            task,
            tools,
            model,
        } => format!(
            "{}: {} [{} tool(s){}]",
            one_line(agent, 40),
            one_line(task, 120),
            tools.len(),
            model
                .as_deref()
                .map(|model| format!(", model {}", one_line(model, 40)))
                .unwrap_or_default()
        ),
        AuditEvent::SubagentFinished {
            agent,
            outcome,
            message,
        } => format!(
            "{} {}{}",
            one_line(agent, 40),
            one_line(outcome, 20),
            message
                .as_ref()
                .map(|message| format!(": {}", one_line(message, 120)))
                .unwrap_or_default()
        ),
        AuditEvent::SessionEnded { reason } => one_line(reason, TEXT),
    }
}

/// What a flow line shows beside the event.
#[derive(Debug, Clone, Copy, Default)]
pub struct FlowColumns {
    /// A column naming each record's session, for a flow of several.
    pub session: bool,
    /// Mark records no signed checkpoint covers yet.
    pub unsigned: bool,
}

fn shorten(text: &str, width: Option<usize>) -> String {
    match width {
        Some(width) if text.chars().count() > width && width > 1 => {
            let mut out: String = text.chars().take(width - 1).collect();
            out.push('…');
            out
        }
        _ => text.to_owned(),
    }
}

/// The parts of a flow line, for a caller that lays out or colors them
/// itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowParts {
    /// The time of day.
    pub time: String,
    /// `<audit session prefix>:<sequence>`.
    pub reference: String,
    pub problem: bool,
    /// No signed checkpoint covers the record, and the caller asked to mark
    /// that.
    pub unsigned: bool,
    /// The record's session name, when the flow has a session column.
    pub session: Option<String>,
    pub depth: usize,
    /// The event type as flows name it.
    pub label: &'static str,
    pub summary: String,
}

pub fn flow_parts(
    audit_session: &str,
    entry: &LoggedRecord,
    signed: bool,
    columns: FlowColumns,
    utc: bool,
) -> FlowParts {
    let event = entry.event();
    let (_, time) = date_and_time(entry.timestamp_ms(), utc);
    FlowParts {
        time,
        reference: format!("{}:{}", short(audit_session), entry.sequence()),
        problem: is_problem(event),
        unsigned: columns.unsigned && !signed,
        session: columns.session.then(|| {
            let name = entry
                .context
                .session
                .as_ref()
                .map_or("-", |session| session.name.as_str());
            one_line(name, 13)
        }),
        depth: entry.context.depth,
        label: kind_label(event.kind()),
        summary: summary(event),
    }
}

/// One record of a flow as a line.
pub fn flow_line(
    audit_session: &str,
    entry: &LoggedRecord,
    signed: bool,
    columns: FlowColumns,
    style: &Style,
) -> String {
    let parts = flow_parts(audit_session, entry, signed, columns, style.utc);
    let session = parts
        .session
        .as_ref()
        .map(|name| format!("{name:<14} "))
        .unwrap_or_default();
    let indent = "  ".repeat(parts.depth);
    // Lay the line out plain to measure it, then color the parts.
    let head = format!("{} {:<13} ", parts.time, parts.reference);
    let marks = format!(
        "{}{} ",
        if parts.problem { '!' } else { ' ' },
        if parts.unsigned { '~' } else { ' ' }
    );
    let used =
        head.chars().count() + marks.chars().count() + session.chars().count() + indent.len() + 18;
    let text = shorten(
        &parts.summary,
        style.width.map(|width| width.saturating_sub(used).max(20)),
    );
    format!(
        "{}{}{}{indent}{} {}",
        style.dim(&head),
        if parts.problem {
            style.bad(&marks)
        } else {
            style.warn(&marks)
        },
        session,
        style.kind(&format!("{:<17}", parts.label)),
        if parts.problem {
            style.bad(&text)
        } else {
            text
        }
    )
}

/// The line for a flow event from a loaded directory.
pub fn flow_event_line(event: &FlowEvent<'_>, columns: FlowColumns, style: &Style) -> String {
    flow_line(
        &event.log.audit_session,
        event.entry,
        event.signed,
        columns,
        style,
    )
}

/// A checkpoint as a flow line.
pub fn checkpoint_line(audit_session: &str, checkpoint: &AuditCheckpoint, style: &Style) -> String {
    let (_, time) = date_and_time(checkpoint.body.daemon_timestamp_unix_ms, style.utc);
    let covers = match checkpoint.body.sequence {
        0 => "signs an empty log".to_owned(),
        1 => "signs record 1".to_owned(),
        last => format!("signs records 1-{last}"),
    };
    style.dim(&format!(
        "{time} {:<13}    checkpoint {} {covers}{}",
        format!("{}:", short(audit_session)),
        checkpoint.body.checkpoint_sequence,
        if checkpoint.body.final_checkpoint {
            " (final: the log is closed)"
        } else {
            ""
        }
    ))
}

/// A line that separates the days of a flow.
pub fn date_line(unix_ms: u64, style: &Style) -> String {
    let (date, _) = date_and_time(unix_ms, style.utc);
    style.dim(&format!(
        "-- {date}{} --",
        if style.utc { " UTC" } else { "" }
    ))
}

/// What verification found for a log, in a few words.
pub fn integrity_text(integrity: &Integrity) -> String {
    match integrity {
        Integrity::Closed => "verified, closed by a final checkpoint".into(),
        Integrity::Open {
            unsigned,
            incomplete_line,
        } => format!(
            "verified so far, no final checkpoint; {unsigned} record(s) after the last signed \
             checkpoint{}",
            if *incomplete_line {
                "; the file ends in an incomplete line"
            } else {
                ""
            }
        ),
        Integrity::Empty => "empty".into(),
        Integrity::Failed {
            line,
            error,
            unread_lines,
        } => format!(
            "FAILED: {}{}",
            one_line(error, 300),
            if *line > 0 {
                format!("; {unread_lines} line(s) after it were not read")
            } else {
                String::new()
            }
        ),
    }
}

pub fn index_text(index: &IndexStatus) -> String {
    match index {
        IndexStatus::NotChecked => "not checked".into(),
        IndexStatus::Matches => "matches".into(),
        IndexStatus::NoCheckpoints => "no checkpoints yet".into(),
        IndexStatus::Disagrees(error) => format!("DISAGREES: {}", one_line(error, 300)),
    }
}

fn count(value: u64) -> String {
    match value {
        0..=9_999 => value.to_string(),
        10_000..=9_999_999 => format!("{:.1}k", value as f64 / 1e3),
        _ => format!("{:.1}M", value as f64 / 1e6),
    }
}

/// The session list as a table.
pub fn sessions_table(sessions: &[SessionSummary], style: &Style) -> String {
    let mut out = String::new();
    let header = format!(
        "{:<9} {:<18} {:<19} {:<19} {:>4} {:>7} {:>5} {:>6} {:>6} {:>7}  {}",
        "SESSION",
        "NAME",
        "FIRST",
        "LAST",
        "LOGS",
        "RECORDS",
        "TURNS",
        "FAILED",
        "ERRORS",
        "TOKENS",
        "INTEGRITY"
    );
    let _ = writeln!(out, "{}", style.dim(&header));
    for session in sessions {
        let (first_date, first_time) = date_and_time(session.first_ms, style.utc);
        let (last_date, last_time) = date_and_time(session.last_ms, style.utc);
        let name = match &session.key {
            SessionKey::Xshell(_) => one_line(&session.name, 17),
            SessionKey::Audit(_) if session.incidental => "(no session)".into(),
            SessionKey::Audit(_) => "(standalone cli)".into(),
        };
        let when = |date: &str, time: &str| {
            if session.records == 0 {
                "-".to_owned()
            } else {
                format!("{date} {}", &time[..8])
            }
        };
        let failed = format!("{:>6}", session.unfinished_turns);
        let errors = format!("{:>6}", session.errors);
        let _ = writeln!(
            out,
            "{:<9} {:<18} {:<19} {:<19} {:>4} {:>7} {:>5} {} {} {:>7}  {}",
            short(session.key.id()),
            name,
            when(&first_date, &first_time),
            when(&last_date, &last_time),
            session.logs.len(),
            session.records,
            session.turns,
            if session.unfinished_turns > 0 {
                style.bad(&failed)
            } else {
                failed
            },
            if session.errors > 0 {
                style.bad(&errors)
            } else {
                errors
            },
            count(session.tokens),
            style.health(session.health)
        );
    }
    out
}

fn field(out: &mut String, style: &Style, name: &str, value: &str) {
    let _ = writeln!(out, "{} {value}", style.dim(&format!("{name:<10}")));
}

fn indented(text: &str) -> String {
    text.lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Everything about one record: where it sits, what covers it, and every
/// field of its event in full.
pub fn event_detail(event: &FlowEvent<'_>, related: &[FlowEvent<'_>], style: &Style) -> String {
    let log: &LogView = event.log;
    let body = &event.entry.record.body;
    let mut out = String::new();
    field(
        &mut out,
        style,
        "record",
        &format!("{}:{}", log.audit_session, body.sequence),
    );
    match &event.entry.context.session {
        Some(session) => field(
            &mut out,
            style,
            "session",
            &format!(
                "{} ({})",
                one_line(&session.name, 60),
                one_line(&session.id, 60)
            ),
        ),
        None => field(&mut out, style, "session", "none named in this log"),
    }
    field(
        &mut out,
        style,
        "log",
        &format!(
            "{} (written by {}, format {})",
            log.path.display(),
            log.origin().label(),
            body.format_version
        ),
    );
    field(
        &mut out,
        style,
        "time",
        &format!(
            "{} (unix ms {}, the audit service's clock)",
            timestamp(body.daemon_timestamp_unix_ms, style.utc),
            body.daemon_timestamp_unix_ms
        ),
    );
    field(&mut out, style, "peer uid", &body.client_uid.to_string());
    if let Some(turn) = &event.entry.context.turn {
        field(&mut out, style, "turn", &one_line(turn, 80));
    }
    field(
        &mut out,
        style,
        "hash",
        &one_line(&event.entry.record.record_hash, 80),
    );
    field(
        &mut out,
        style,
        "previous",
        &one_line(&body.previous_hash, 80),
    );
    match log.signing_checkpoint(body.sequence) {
        Some(checkpoint) => field(
            &mut out,
            style,
            "signed",
            &style.good(&format!(
                "by checkpoint {} (records 1-{}) at {}, key {}",
                checkpoint.body.checkpoint_sequence,
                checkpoint.body.sequence,
                timestamp(checkpoint.body.daemon_timestamp_unix_ms, style.utc),
                one_line(&checkpoint.body.signing_key_id, 40)
            )),
        ),
        None => field(
            &mut out,
            style,
            "signed",
            &style.warn(
                "NO: no checkpoint covers it yet. Only the unkeyed hash chain does, which anyone \
                 able to write the log can recompute",
            ),
        ),
    }
    let state = integrity_text(&log.integrity);
    field(
        &mut out,
        style,
        "log state",
        &match log.health() {
            Health::Verified => style.good(&state),
            Health::Open => style.warn(&state),
            Health::Failed => style.bad(&state),
        },
    );
    if let IndexStatus::Disagrees(_) = &log.index {
        field(
            &mut out,
            style,
            "index",
            &style.bad(&index_text(&log.index)),
        );
    }
    out.push('\n');

    let encoded = serde_json::to_value(&body.event).unwrap_or(Value::Null);
    field(&mut out, style, "type", body.event.kind());
    if let Value::Object(fields) = &encoded {
        for (name, value) in fields {
            if name == "type" {
                continue;
            }
            match value {
                Value::String(text) if name == "data" && body.event.kind() == "terminal_stream" => {
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(text)
                        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                    match decoded {
                        Ok(decoded) => {
                            let _ = writeln!(out, "{}", style.dim("data (decoded)"));
                            let _ = writeln!(out, "{}", indented(&block(&decoded)));
                        }
                        Err(_) => field(&mut out, style, name, &one_line(text, 200)),
                    }
                }
                Value::String(text) if text.contains('\n') || text.chars().count() > 100 => {
                    let _ = writeln!(out, "{}", style.dim(name));
                    let _ = writeln!(out, "{}", indented(&block(text)));
                }
                Value::String(text) => field(&mut out, style, name, &block(text)),
                Value::Object(_) | Value::Array(_) => {
                    let pretty = serde_json::to_string_pretty(value).unwrap_or_default();
                    let _ = writeln!(out, "{}", style.dim(name));
                    let _ = writeln!(out, "{}", indented(&block(&pretty)));
                }
                other => field(&mut out, style, name, &other.to_string()),
            }
        }
    }
    if !related.is_empty() {
        let _ = writeln!(out, "\n{}", style.dim("same tool call"));
        let narrow = Style {
            width: style.width,
            ..*style
        };
        for other in related {
            let _ = writeln!(
                out,
                "{}",
                flow_event_line(other, FlowColumns::default(), &narrow)
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subagent_record_names_its_model_only_when_it_has_its_own() {
        let started = |model: Option<&str>| AuditEvent::SubagentStarted {
            agent: "delegate-1".into(),
            task: "read the notes".into(),
            tools: vec!["read_file".into()],
            model: model.map(str::to_owned),
        };
        assert_eq!(
            summary(&started(None)),
            "delegate-1: read the notes [1 tool(s)]"
        );
        assert_eq!(
            summary(&started(Some("small"))),
            "delegate-1: read the notes [1 tool(s), model small]"
        );
        // Without a model the record is written as before, so records from
        // earlier formats hash unchanged.
        let json = serde_json::to_value(started(None)).unwrap();
        assert!(json.get("model").is_none(), "{json}");
        assert_eq!(
            serde_json::to_value(started(Some("small"))).unwrap()["model"],
            "small"
        );
    }

    #[test]
    fn recorded_text_cannot_drive_the_terminal() {
        let hostile = "ok\x1b[2J\x1b]0;title\x07\r\nnext\u{202e}reversed";
        let line = one_line(hostile, 200);
        assert!(!line.contains('\x1b') && !line.contains('\r') && !line.contains('\n'));
        assert!(!line.contains('\u{202e}') && !line.contains('\x07'));
        assert!(line.contains("\\e[2J") && line.contains('↵'));

        let text = block(hostile);
        assert!(!text.contains('\x1b') && !text.contains('\r') && !text.contains('\u{202e}'));
        assert!(text.contains('\n'), "a block keeps its line breaks");

        let event = AuditEvent::ToolResult {
            call_id: "c".into(),
            name: "run_shell\x1b[31m".into(),
            result: hostile.into(),
            outcome: None,
            images: Vec::new(),
        };
        assert!(!summary(&event).contains('\x1b'));
    }

    #[test]
    fn f26_a_tool_result_shows_an_outcome_other_than_ok() {
        let result = |outcome: Option<&str>| AuditEvent::ToolResult {
            call_id: "c".into(),
            name: "run_shell".into(),
            result: "tool error: looks bad".into(),
            outcome: outcome.map(str::to_owned),
            images: Vec::new(),
        };
        // A record from before the field, and an ordinary result, read as
        // they did.
        assert!(summary(&result(None)).starts_with("run_shell -> "));
        assert!(summary(&result(Some("ok"))).starts_with("run_shell -> "));
        assert!(summary(&result(Some("refused"))).starts_with("run_shell [refused] -> "));
        assert!(!summary(&result(Some("x\x1b[2J"))).contains('\x1b'));

        // The field is absent, not null, when there is no outcome, so an
        // earlier record's bytes are unchanged.
        let old = serde_json::to_value(result(None)).unwrap();
        assert!(old.get("outcome").is_none(), "{old}");
        assert_eq!(
            serde_json::to_value(result(Some("timed_out"))).unwrap()["outcome"],
            "timed_out"
        );
    }

    #[test]
    fn one_line_shortens_by_characters() {
        assert_eq!(one_line("héllo wörld", 5), "héllo…");
        assert_eq!(one_line("short  \n", 10), "short");
        assert_eq!(shorten("abcdef", Some(4)), "abc…");
        assert_eq!(shorten("abcdef", None), "abcdef");
    }

    #[test]
    fn type_labels_map_back_to_types() {
        for kind in [
            "logical_session_attached",
            "logical_session_detached",
            "working_directory_changed",
            "tool_result",
        ] {
            assert_eq!(kind_from_label(kind_label(kind)), kind);
            assert_eq!(kind_from_label(kind), kind);
        }
    }

    #[test]
    fn a_turns_use_is_summarized_from_its_measures() {
        let usage = serde_json::json!({
            "model_rounds": {"assurance": "enforced", "limit": 128, "used": 6},
            "tokens": {"assurance": "unavailable"},
            "wall_time_ms": {"assurance": "enforced", "used": 1200}
        });
        assert_eq!(turn_usage(&usage), "model_rounds 6/128, wall_time_ms 1200");
    }

    #[test]
    fn times_are_formatted_in_utc_on_request() {
        let (date, time) = date_and_time(1_763_510_400_123, true);
        assert_eq!(date, "2025-11-19");
        assert_eq!(time, "00:00:00.123");
    }
}
