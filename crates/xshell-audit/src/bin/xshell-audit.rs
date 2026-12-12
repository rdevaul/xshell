use anyhow::{Context, Result};
use clap::{Args as ClapArgs, Parser, Subcommand, ValueEnum};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use xshell_audit::render::{self, FlowColumns, Style};
use xshell_audit::{
    AuditConfig, AuditDirectory, AuditView, FlowEvent, FlowFilter, Followed, Follower, Health,
    IndexRead, IndexStatus, Integrity, LogView, LoggedRecord, SessionKey, TrustedKey, is_problem,
    short,
};

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Check and explore xshell audit logs",
    long_about = "Check and explore xshell audit logs.\n\n\
        Every command verifies each log it reads before showing anything from it: record hashes, \
        the hash chain, sequence numbers, and each checkpoint's signature. A record is shown \
        only if its log verified up to it."
)]
struct Args {
    /// The audit directory (holding `sessions/`). Defaults to
    /// `audit.directory` in the xshell configuration.
    #[arg(long, global = true, value_name = "PATH", env = "XSHELL_AUDIT_DIR")]
    dir: Option<PathBuf>,

    /// The xshell configuration to take the audit directory from. Defaults to
    /// `$XSHELL_CONFIG`, then `~/.config/xshell/config.toml`.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// The public key checkpoints must be signed with. Defaults to the
    /// `signing-key.pub` beside the logs, which whoever can rewrite the logs
    /// can usually rewrite too.
    #[arg(long, global = true, value_name = "PATH")]
    public_key: Option<PathBuf>,

    /// Print JSON: one object for `check`, `sessions` and `event`, one per
    /// line for `show` and `tail`.
    #[arg(long, global = true)]
    json: bool,

    /// Show times in UTC, not local time.
    #[arg(long, global = true)]
    utc: bool,

    #[arg(long, global = true, value_enum, default_value_t = Color::Auto)]
    color: Color,

    /// Do not note that the key beside the logs is in use.
    #[arg(long, short, global = true)]
    quiet: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Color {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Verify every log and compare each with the checkpoint index.
    Check {
        /// Fail for a log without a final checkpoint. Without this, such a
        /// log is reported as open: it may still be being written.
        #[arg(long)]
        require_final: bool,

        /// List every log, not only those that are open or failed.
        #[arg(long, short)]
        verbose: bool,
    },
    /// List xshell sessions with what happened in each.
    Sessions {
        /// Also list logs that name no session and no CLI, such as probes of
        /// the audit service.
        #[arg(long)]
        all: bool,
    },
    /// Show the flow of events of one session, or of all of them.
    Show {
        /// An xshell session ID or its prefix, a session name, or an audit
        /// session ID or its prefix. Without it, every session is shown.
        session: Option<String>,

        #[command(flatten)]
        filter: FilterArgs,

        /// Show only the last N events.
        #[arg(long, value_name = "N")]
        last: Option<usize>,

        /// Also show signed checkpoints.
        #[arg(long)]
        checkpoints: bool,

        #[command(flatten)]
        width: WidthArgs,
    },
    /// Show one record in full.
    Event {
        /// `<audit session ID or prefix>:<sequence>`, as `show` prints it.
        reference: String,
    },
    /// Browse sessions, events and log states full-screen.
    Tui {
        /// Open on this session: an xshell session ID or its prefix, a
        /// session name, or an audit session ID or its prefix.
        session: Option<String>,
    },
    /// Show events as they are logged, in every session.
    Tail {
        /// Follow only this session: an xshell session ID or its prefix, a
        /// session name, or an audit session ID or its prefix.
        #[arg(long, value_name = "SESSION")]
        session: Option<String>,

        #[command(flatten)]
        filter: FilterArgs,

        /// Events already logged to show first.
        #[arg(long, short = 'n', value_name = "N", default_value_t = 10)]
        lines: usize,

        /// Also show signed checkpoints.
        #[arg(long)]
        checkpoints: bool,

        /// How often to look for new events, in milliseconds.
        #[arg(long, value_name = "MS", default_value_t = 500)]
        interval: u64,

        #[command(flatten)]
        width: WidthArgs,
    },
}

#[derive(Debug, ClapArgs)]
struct FilterArgs {
    /// Keep only these event types, such as `tool_decision,agent_error`.
    #[arg(long = "type", value_name = "TYPES", value_delimiter = ',')]
    types: Vec<String>,

    /// Keep only the events of this turn (a turn ID or its prefix).
    #[arg(long, value_name = "ID")]
    turn: Option<String>,

    /// Keep only events whose record contains this text, in any case.
    #[arg(long, value_name = "TEXT")]
    grep: Option<String>,

    /// Keep only records of something going wrong: errors, turns and
    /// subagents that did not complete, calls that were not approved,
    /// responses that were cut off.
    #[arg(long)]
    problems: bool,
}

impl FilterArgs {
    fn filter(&self) -> FlowFilter {
        FlowFilter {
            types: self
                .types
                .iter()
                .map(|kind| render::kind_from_label(kind.trim()).to_owned())
                .collect(),
            turn: self.turn.clone(),
            grep: self.grep.clone(),
            problems: self.problems,
        }
    }
}

#[derive(Debug, ClapArgs)]
struct WidthArgs {
    /// Shorten lines to this many columns. Defaults to the terminal's width;
    /// output that is not a terminal is not shortened.
    #[arg(long, value_name = "COLUMNS", conflicts_with = "wide")]
    width: Option<usize>,

    /// Never shorten a line.
    #[arg(long)]
    wide: bool,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    audit: AuditConfig,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("xshell-audit: {error:#}");
            ExitCode::from(2)
        }
    }
}

/// Runs the command. `Ok(false)` means it ran and found a log that cannot
/// be trusted.
fn run(args: Args) -> Result<bool> {
    let directory = AuditDirectory::new(audit_directory(&args)?);
    let adjacent_key = args.public_key.is_none();
    let key_path = args
        .public_key
        .clone()
        .unwrap_or_else(|| directory.public_key());
    let key = TrustedKey::load(&key_path)?;
    if adjacent_key && !args.quiet {
        eprintln!(
            "note: using the public key beside the logs; authenticity needs a separately kept \
             copy (--public-key)"
        );
    }
    let terminal = std::io::stdout().is_terminal();
    let mut style = Style {
        color: match args.color {
            Color::Always => true,
            Color::Never => false,
            Color::Auto => terminal && std::env::var_os("NO_COLOR").is_none(),
        },
        utc: args.utc,
        width: None,
    };
    match &args.command {
        Command::Check {
            require_final,
            verbose,
        } => {
            let view = AuditView::load(&directory, &key)?;
            check(
                &directory,
                &key,
                &key_path,
                &view,
                *require_final,
                *verbose,
                args.json,
                &style,
            )
        }
        Command::Sessions { all } => {
            let view = AuditView::load(&directory, &key)?;
            sessions(&view, *all, args.json, &style)
        }
        Command::Show {
            session,
            filter,
            last,
            checkpoints,
            width,
        } => {
            style.width = line_width(width, terminal);
            let view = AuditView::load(&directory, &key)?;
            show(
                &view,
                session.as_deref(),
                &filter.filter(),
                *last,
                *checkpoints,
                args.json,
                &style,
            )
        }
        Command::Event { reference } => {
            style.width = terminal.then(terminal_width).flatten();
            let view = AuditView::load(&directory, &key)?;
            let event = view.resolve(reference)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&flow_json(&event))?);
            } else {
                print!(
                    "{}",
                    render::event_detail(&event, &view.related(&event), &style)
                );
            }
            Ok(event.log.health() != Health::Failed)
        }
        Command::Tui { session } => {
            let mut app =
                xshell_audit::tui::App::new(directory, key, adjacent_key, args.utc, style.color)?;
            if let Some(session) = session {
                app.open_selector(session)?;
            }
            xshell_audit::tui::run(app)?;
            Ok(true)
        }
        Command::Tail {
            session,
            filter,
            lines,
            checkpoints,
            interval,
            width,
        } => {
            style.width = line_width(width, terminal);
            tail(
                Follower::new(directory, key),
                session.as_deref(),
                &filter.filter(),
                *lines,
                *checkpoints,
                Duration::from_millis((*interval).max(50)),
                args.json,
                &style,
            )
        }
    }
}

fn audit_directory(args: &Args) -> Result<PathBuf> {
    if let Some(directory) = &args.dir {
        return Ok(directory.clone());
    }
    let config = match &args.config {
        Some(path) => path.clone(),
        None => match std::env::var_os("XSHELL_CONFIG") {
            Some(path) => PathBuf::from(path),
            None => PathBuf::from(std::env::var_os("HOME").context(
                "no audit directory: pass --dir, or set HOME to find the xshell configuration",
            )?)
            .join(".config/xshell/config.toml"),
        },
    };
    let source = std::fs::read_to_string(&config).with_context(|| {
        format!(
            "no audit directory: pass --dir, or name it as audit.directory in {}",
            config.display()
        )
    })?;
    let parsed: ConfigFile = toml::from_str(&source)
        .with_context(|| format!("invalid configuration file {}", config.display()))?;
    parsed
        .audit
        .directory
        .with_context(|| format!("{} sets no audit.directory; pass --dir", config.display()))
}

fn line_width(args: &WidthArgs, terminal: bool) -> Option<usize> {
    if args.wide {
        None
    } else if let Some(width) = args.width {
        Some(width)
    } else if terminal {
        terminal_width()
    } else {
        None
    }
}

fn terminal_width() -> Option<usize> {
    // SAFETY: `winsize` is plain data, for which all-zero bytes are valid.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer, which
    // refers to a live value owned by this frame.
    let result = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
    (result == 0 && size.ws_col > 0).then_some(size.ws_col as usize)
}

fn integrity_json(integrity: &Integrity) -> Value {
    match integrity {
        Integrity::Closed => json!({"state": "closed"}),
        Integrity::Open {
            unsigned,
            incomplete_line,
        } => json!({
            "state": "open",
            "unsigned_records": unsigned,
            "incomplete_line": incomplete_line,
        }),
        Integrity::Empty => json!({"state": "empty"}),
        Integrity::Failed {
            line,
            error,
            unread_lines,
        } => json!({
            "state": "failed",
            "line": line,
            "error": error,
            "unread_lines": unread_lines,
        }),
    }
}

fn index_json(index: &IndexStatus) -> Value {
    match index {
        IndexStatus::NotChecked => json!({"state": "not_checked"}),
        IndexStatus::Matches => json!({"state": "matches"}),
        IndexStatus::NoCheckpoints => json!({"state": "no_checkpoints"}),
        IndexStatus::Disagrees(error) => json!({"state": "disagrees", "error": error}),
    }
}

fn log_json(log: &LogView) -> Value {
    json!({
        "audit_session": log.audit_session,
        "path": log.path,
        "written_by": log.origin().label(),
        "format_version": log.format_version,
        "records": log.records.len(),
        "checkpoints": log.checkpoints.len(),
        "signed_records": log.signed_records(),
        "integrity": integrity_json(&log.integrity),
        "index": index_json(&log.index),
    })
}

fn record_json(audit_session: &str, entry: &LoggedRecord, signed: Option<bool>) -> Value {
    json!({
        "ref": format!("{}:{}", short(audit_session), entry.sequence()),
        "audit_session": audit_session,
        "sequence": entry.sequence(),
        "timestamp_unix_ms": entry.timestamp_ms(),
        "client_uid": entry.record.body.client_uid,
        "record_hash": entry.record.record_hash,
        "signed": signed,
        "session": entry.context.session.as_ref().map(|session| json!({
            "id": session.id,
            "name": session.name,
        })),
        "turn": entry.context.turn,
        "depth": entry.context.depth,
        "problem": is_problem(entry.event()),
        "event": entry.event(),
    })
}

fn flow_json(event: &FlowEvent<'_>) -> Value {
    record_json(&event.log.audit_session, event.entry, Some(event.signed))
}

#[allow(clippy::too_many_arguments)]
fn check(
    directory: &AuditDirectory,
    key: &TrustedKey,
    key_path: &Path,
    view: &AuditView,
    require_final: bool,
    verbose: bool,
    json: bool,
    style: &Style,
) -> Result<bool> {
    let count = |health: Health| {
        view.logs
            .iter()
            .filter(|log| log.health() == health)
            .count()
    };
    let failed = count(Health::Failed);
    let open = count(Health::Open);
    let index_failed =
        matches!(view.index, IndexRead::Unusable(_)) || !view.missing_logs.is_empty();
    let passed = failed == 0 && !index_failed && !(require_final && open > 0);
    let records: usize = view.logs.iter().map(|log| log.records.len()).sum();
    let signed: u64 = view.logs.iter().map(LogView::signed_records).sum();

    if json {
        let report = json!({
            "directory": directory.root(),
            "public_key": key_path,
            "key_id": key.key_id(),
            "passed": passed,
            "logs": view.logs.iter().map(log_json).collect::<Vec<_>>(),
            "index": match &view.index {
                IndexRead::Absent => json!({"state": "absent"}),
                IndexRead::Read => json!({"state": "read"}),
                IndexRead::Unusable(error) => json!({"state": "unusable", "error": error}),
            },
            "sessions_in_index_without_a_log": view.missing_logs,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(passed);
    }

    println!("audit directory: {}", directory.root().display());
    println!(
        "public key: {} (key ID {})",
        key_path.display(),
        key.key_id()
    );
    for log in &view.logs {
        let health = log.health();
        if !verbose && health == Health::Verified {
            continue;
        }
        println!(
            "{:<8} {}  {} record(s), {} signed, written by {}",
            style.health(health),
            log.audit_session,
            log.records.len(),
            log.signed_records(),
            log.origin().label()
        );
        if health != Health::Verified {
            println!("         {}", render::integrity_text(&log.integrity));
        }
        if let IndexStatus::Disagrees(_) = &log.index {
            println!(
                "         index {}",
                style.bad(&render::index_text(&log.index))
            );
        }
    }
    for session in &view.missing_logs {
        println!(
            "{:<8} {session}  the checkpoint index holds this session but it has no log: the \
             log was removed",
            style.bad("MISSING")
        );
    }
    println!(
        "logs: {}  verified and closed: {}  open: {}  failed: {}",
        view.logs.len(),
        count(Health::Verified),
        open,
        failed
    );
    println!(
        "records: {records}  signed: {signed}  after the last signed checkpoint: {}",
        records as u64 - signed.min(records as u64)
    );
    match &view.index {
        IndexRead::Absent => println!("checkpoint index: none in this directory, not checked"),
        IndexRead::Unusable(error) => println!(
            "checkpoint index: {}",
            style.bad(&format!("UNUSABLE: {}", render::one_line(error, 300)))
        ),
        IndexRead::Read => {
            let disagree = view
                .logs
                .iter()
                .filter(|log| matches!(log.index, IndexStatus::Disagrees(_)))
                .count();
            println!(
                "checkpoint index: {} log(s) match, {disagree} disagree, {} session(s) without \
                 a log",
                view.logs
                    .iter()
                    .filter(|log| log.index == IndexStatus::Matches)
                    .count(),
                view.missing_logs.len()
            );
        }
    }
    if open > 0 {
        println!(
            "{}",
            style.warn(&format!(
                "{open} log(s) have no final checkpoint. That is expected for a session still \
                 running and for one whose writer was killed; it is also what a log with its \
                 tail removed looks like. Records after a log's last signed checkpoint are \
                 covered only by the unkeyed hash chain."
            ))
        );
    }
    println!(
        "result: {}",
        if passed {
            style.good("passed")
        } else {
            style.bad("FAILED")
        }
    );
    Ok(passed)
}

fn sessions(view: &AuditView, all: bool, json: bool, style: &Style) -> Result<bool> {
    let every = view.sessions();
    let hidden = every.iter().filter(|session| session.incidental).count();
    let listed: Vec<_> = every
        .into_iter()
        .filter(|session| all || !session.incidental)
        .collect();
    if json {
        let rows: Vec<Value> = listed
            .iter()
            .map(|session| {
                json!({
                    "id": session.key.id(),
                    "kind": match &session.key {
                        SessionKey::Xshell(_) => "xshell_session",
                        SessionKey::Audit(_) => "audit_session",
                    },
                    "name": session.name,
                    "host": session.host,
                    "user": session.user,
                    "audit_sessions": session
                        .logs
                        .iter()
                        .map(|log| view.logs[*log].audit_session.as_str())
                        .collect::<Vec<_>>(),
                    "first_unix_ms": session.first_ms,
                    "last_unix_ms": session.last_ms,
                    "records": session.records,
                    "turns": session.turns,
                    "turns_not_completed": session.unfinished_turns,
                    "agent_errors": session.errors,
                    "tokens": session.tokens,
                    "integrity": session.health.label(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        print!("{}", render::sessions_table(&listed, style));
        if !all && hidden > 0 {
            println!(
                "{}",
                style.dim(&format!(
                    "{hidden} log(s) that name no session are not listed (--all)"
                ))
            );
        }
    }
    warn_about_failures(view.logs.iter(), style);
    Ok(view.health() != Health::Failed)
}

/// Say on stderr which of the logs behind an answer cannot be trusted.
fn warn_about_failures<'a>(logs: impl Iterator<Item = &'a LogView>, style: &Style) -> bool {
    let mut any = false;
    for log in logs.filter(|log| log.health() == Health::Failed) {
        any = true;
        let reason = match &log.index {
            IndexStatus::Disagrees(_) => format!("index {}", render::index_text(&log.index)),
            _ => render::integrity_text(&log.integrity),
        };
        eprintln!(
            "{}",
            style.bad(&format!(
                "INTEGRITY: audit session {}: {reason}",
                log.audit_session
            ))
        );
    }
    any
}

fn show(
    view: &AuditView,
    selector: Option<&str>,
    filter: &FlowFilter,
    last: Option<usize>,
    checkpoints: bool,
    json: bool,
    style: &Style,
) -> Result<bool> {
    let key = selector.map(|selector| view.select(selector)).transpose()?;
    let mut flow = view.flow(key.as_ref(), filter);
    if let Some(last) = last {
        flow.drain(..flow.len().saturating_sub(last));
    }
    let columns = FlowColumns {
        session: key.is_none(),
        unsigned: true,
    };
    let mut out = std::io::stdout().lock();
    let mut day = String::new();
    let mut shown_logs: Vec<&LogView> = Vec::new();
    for event in &flow {
        if !shown_logs.iter().any(|log| std::ptr::eq(*log, event.log)) {
            shown_logs.push(event.log);
        }
        if json {
            writeln!(out, "{}", flow_json(event))?;
            continue;
        }
        let (date, _) = render::date_and_time(event.entry.timestamp_ms(), style.utc);
        if date != day {
            writeln!(
                out,
                "{}",
                render::date_line(event.entry.timestamp_ms(), style)
            )?;
            day = date;
        }
        writeln!(out, "{}", render::flow_event_line(event, columns, style))?;
        if checkpoints {
            for checkpoint in event
                .log
                .checkpoints
                .iter()
                .filter(|checkpoint| checkpoint.body.sequence == event.entry.sequence())
            {
                writeln!(
                    out,
                    "{}",
                    render::checkpoint_line(&event.log.audit_session, checkpoint, style)
                )?;
            }
        }
    }
    out.flush()?;
    // A failed log may have contributed no record at all, so the selection
    // decides which failures matter, not what was printed.
    let involved = view.logs.iter().filter(|log| match &key {
        None => true,
        Some(SessionKey::Audit(id)) => &log.audit_session == id,
        Some(SessionKey::Xshell(id)) => {
            shown_logs.iter().any(|shown| std::ptr::eq(*shown, *log))
                || log.records.iter().any(|entry| {
                    entry
                        .context
                        .session
                        .as_ref()
                        .is_some_and(|session| &session.id == id)
                })
        }
    });
    let failed = warn_about_failures(involved, style);
    if !json && flow.iter().any(|event| !event.signed) {
        eprintln!(
            "{}",
            style.warn("~ marks a record no signed checkpoint covers yet")
        );
    }
    Ok(!failed)
}

#[allow(clippy::too_many_arguments)]
fn tail(
    mut follower: Follower,
    selector: Option<&str>,
    filter: &FlowFilter,
    backlog: usize,
    checkpoints: bool,
    interval: Duration,
    json: bool,
    style: &Style,
) -> Result<bool> {
    let wanted = |audit_session: &str, entry: Option<&LoggedRecord>| match selector {
        None => true,
        Some(selector) => {
            audit_session.starts_with(selector)
                || entry
                    .and_then(|entry| entry.context.session.as_ref())
                    .is_some_and(|session| {
                        session.id.starts_with(selector) || session.name == selector
                    })
        }
    };
    let columns = FlowColumns {
        session: true,
        unsigned: false,
    };
    let mut first = true;
    loop {
        let mut items: Vec<Followed> = follower
            .poll()?
            .into_iter()
            .filter(|item| match item {
                Followed::Record {
                    audit_session,
                    entry,
                } => wanted(audit_session, Some(entry)) && filter.matches(entry),
                Followed::Checkpoint { audit_session, .. } => {
                    checkpoints && wanted(audit_session, None)
                }
                Followed::Failure { .. } => true,
            })
            .collect();
        if first {
            // Of what was already logged, keep the last events and every
            // failure.
            let mut records = items
                .iter()
                .filter(|item| !matches!(item, Followed::Failure { .. }))
                .count();
            items.retain(|item| {
                if matches!(item, Followed::Failure { .. }) {
                    return true;
                }
                records -= 1;
                records < backlog
            });
            first = false;
        }
        let mut out = std::io::stdout().lock();
        for item in &items {
            match item {
                Followed::Record {
                    audit_session,
                    entry,
                } => {
                    if json {
                        writeln!(out, "{}", record_json(audit_session, entry, None))?;
                    } else {
                        writeln!(
                            out,
                            "{}",
                            render::flow_line(audit_session, entry, false, columns, style)
                        )?;
                    }
                }
                Followed::Checkpoint {
                    audit_session,
                    checkpoint,
                } => {
                    if json {
                        writeln!(
                            out,
                            "{}",
                            json!({"audit_session": audit_session, "checkpoint": checkpoint})
                        )?;
                    } else {
                        writeln!(
                            out,
                            "{}",
                            render::checkpoint_line(audit_session, checkpoint, style)
                        )?;
                    }
                }
                Followed::Failure {
                    audit_session,
                    path,
                    error,
                } => {
                    if json {
                        writeln!(
                            out,
                            "{}",
                            json!({"failure": {
                                "audit_session": audit_session,
                                "path": path,
                                "error": error,
                            }})
                        )?;
                    } else {
                        out.flush()?;
                        eprintln!(
                            "{}",
                            style.bad(&format!(
                                "INTEGRITY: audit session {audit_session}: {}; it is no longer \
                                 followed ({})",
                                render::one_line(error, 300),
                                path.display()
                            ))
                        );
                    }
                }
            }
        }
        out.flush()?;
        drop(out);
        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_well_formed() {
        use clap::CommandFactory;
        Args::command().debug_assert();
    }

    #[test]
    fn type_filters_accept_labels_and_types() {
        let args = Args::parse_from([
            "xshell-audit",
            "show",
            "--type",
            "attached,tool_result",
            "--problems",
        ]);
        let Command::Show { filter, .. } = args.command else {
            panic!("not show");
        };
        let filter = filter.filter();
        assert_eq!(filter.types, ["logical_session_attached", "tool_result"]);
        assert!(filter.problems);
    }

    #[test]
    fn a_directory_without_one_named_is_an_error_that_says_how_to_name_it() {
        let args = Args::parse_from([
            "xshell-audit",
            "--config",
            "/nonexistent/xshell.toml",
            "check",
        ]);
        if args.dir.is_none() {
            let error = format!("{:#}", audit_directory(&args).unwrap_err());
            assert!(error.contains("--dir"), "{error}");
        }
    }
}
