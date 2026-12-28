//! `xshell-audit` against a directory written by this build's log writer.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use tempfile::TempDir;
use xshell_audit::{AuditEvent, AuditLogWriter, SigningIdentity};

const SESSION: &str = "5e55104a-0000-4000-8000-000000000001";

struct Fixture {
    temp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        SigningIdentity::load_or_create(temp.path()).unwrap();
        Self { temp }
    }

    fn writer(&self, interval: u64) -> AuditLogWriter {
        let identity = SigningIdentity::load_or_create(self.temp.path()).unwrap();
        AuditLogWriter::create(self.temp.path(), identity, 501, interval).unwrap()
    }

    /// A closed log of one turn whose tool result tries to drive the
    /// terminal. Returns the audit session and the log's path.
    fn session_log(&self) -> (String, PathBuf) {
        let mut writer = self.writer(4);
        for event in [
            AuditEvent::LogicalSessionAttached {
                action: "xshelld_execution".into(),
                session_id: SESSION.into(),
                name: "bracket".into(),
                host_id: "host".into(),
                host_alias: "bench".into(),
                user: "rich".into(),
                terminal_stream: Some(false),
            },
            input("Model the bracket"),
            AuditEvent::ToolRequested {
                call_id: "call-1".into(),
                name: "run_shell".into(),
                arguments: serde_json::json!({"command": "ls -la"}),
            },
            AuditEvent::ToolDecision {
                call_id: "call-1".into(),
                decision: "deny".into(),
                basis: None,
                approval: None,
            },
            AuditEvent::ToolResult {
                call_id: "call-1".into(),
                name: "run_shell".into(),
                result: "first line\nsecond \x1b[2Jline".into(),
                outcome: None,
                images: Vec::new(),
            },
        ] {
            writer.append(event).unwrap();
        }
        let id = writer.session_id().to_owned();
        let path = writer.path().to_owned();
        writer.close().unwrap();
        (id, path)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_xshell-audit"))
            .arg("--dir")
            .arg(self.temp.path())
            .args(args)
            .env_remove("XSHELL_AUDIT_DIR")
            .env_remove("NO_COLOR")
            .output()
            .unwrap()
    }
}

fn input(text: &str) -> AuditEvent {
    AuditEvent::Input {
        route: "agent".into(),
        text: text.into(),
        images: Vec::new(),
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn check_passes_a_sound_directory_and_fails_a_changed_one() {
    let fixture = Fixture::new();
    let (id, path) = fixture.session_log();
    let mut open = fixture.writer(16);
    open.append(input("still running")).unwrap();

    let output = fixture.run(&["check"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{text}{}", stderr(&output));
    assert!(
        text.contains("logs: 2  verified and closed: 1  open: 1  failed: 0"),
        "{text}"
    );
    assert!(text.contains("result: passed"), "{text}");
    assert!(
        stderr(&output).contains("--public-key"),
        "the adjacent key is noted"
    );
    assert!(
        !text.contains(&id),
        "a verified log is listed only with --verbose"
    );
    assert!(stdout(&fixture.run(&["check", "--verbose"])).contains(&id));

    // An open log is a failure only on request.
    let output = fixture.run(&["check", "--require-final"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).contains("result: FAILED"));

    let report: serde_json::Value =
        serde_json::from_slice(&fixture.run(&["--json", "check"]).stdout).unwrap();
    assert_eq!(report["passed"], true);
    assert_eq!(report["logs"].as_array().unwrap().len(), 2);

    let contents = fs::read_to_string(&path).unwrap();
    fs::write(&path, contents.replace("ls -la", "ls -lA")).unwrap();
    let output = fixture.run(&["check"]);
    let text = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("record hash mismatch on line 3"), "{text}");
    assert!(text.contains("result: FAILED"), "{text}");

    // Every other command says so too, and exits 1.
    let output = fixture.run(&["show", "bracket"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("INTEGRITY: audit session"),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).contains("Model the bracket"));
    assert!(
        !stdout(&output).contains("run_shell"),
        "nothing from the failed line on"
    );
    assert_eq!(fixture.run(&["sessions"]).status.code(), Some(1));
}

#[test]
fn sessions_show_and_event_read_a_session() {
    let fixture = Fixture::new();
    let (id, _) = fixture.session_log();
    let short = &id[..8];

    let output = fixture.run(&["-q", "sessions"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(text.contains("5e55104a  bracket"), "{text}");
    assert!(text.contains("verified"), "{text}");
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));

    let output = fixture.run(&["-q", "show", "bracket"]);
    let text = stdout(&output);
    assert!(output.status.success(), "{}", stderr(&output));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 6, "a date line and five records: {text}");
    assert!(lines[1].contains(&format!("{short}:1")) && lines[1].contains("attached"));
    assert!(
        lines[4].contains('!') && lines[4].contains("deny"),
        "{text}"
    );
    // Recorded text cannot reach the terminal as control characters.
    assert!(lines[5].contains("first line↵second \\e[2Jline"), "{text}");
    assert!(
        !text.contains('\x1b'),
        "no color and no escapes off a terminal"
    );

    let text = stdout(&fixture.run(&["-q", "show", "--problems", "--type", "tool_decision"]));
    assert_eq!(text.lines().count(), 2, "{text}");
    let text = stdout(&fixture.run(&["-q", "show", "--last", "2", "--checkpoints"]));
    assert!(text.contains("checkpoint 2 signs records 1-5"), "{text}");
    assert!(text.contains("final"), "{text}");

    let records: Vec<serde_json::Value> = stdout(&fixture.run(&["-q", "--json", "show", "5e55"]))
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 5);
    assert_eq!(records[3]["ref"], format!("{short}:4"));
    assert_eq!(records[3]["problem"], true);
    assert_eq!(records[3]["signed"], true);
    assert_eq!(records[3]["session"]["name"], "bracket");
    assert_eq!(records[3]["event"]["type"], "tool_decision");

    let output = fixture.run(&["-q", "--utc", "event", &format!("{short}:5")]);
    let text = stdout(&output);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(text.contains(&format!("record     {id}:5")), "{text}");
    assert!(text.contains("by checkpoint 2 (records 1-5)"), "{text}");
    assert!(
        text.contains("    first line\n    second \\e[2Jline"),
        "{text}"
    );
    assert!(text.contains("same tool call"), "{text}");
    assert!(text.contains(&format!("{short}:3")) && text.contains(&format!("{short}:4")));
    assert!(!text.contains('\x1b'));

    let output = fixture.run(&["-q", "event", &format!("{short}:77")]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("has no record 77"));
    assert_eq!(
        fixture.run(&["-q", "show", "nobody"]).status.code(),
        Some(2)
    );
}

#[test]
fn tail_shows_records_as_they_are_logged() {
    let fixture = Fixture::new();
    fixture.session_log();
    let mut child = Command::new(env!("CARGO_BIN_EXE_xshell-audit"))
        .arg("--dir")
        .arg(fixture.temp.path())
        .args(["-q", "tail", "-n", "1", "--interval", "50"])
        .env_remove("XSHELL_AUDIT_DIR")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (sender, lines) = mpsc::channel();
    let reader = BufReader::new(child.stdout.take().unwrap());
    std::thread::spawn(move || {
        for line in reader.lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let next = || {
        lines
            .recv_timeout(Duration::from_secs(20))
            .expect("tail printed nothing in time")
    };

    // Of what was already there, only the last record.
    let line = next();
    assert!(
        line.contains("tool_result") && line.contains("bracket"),
        "{line}"
    );

    // A session that starts afterwards, and a record added to it later.
    let mut writer = fixture.writer(16);
    writer.append(input("a new session")).unwrap();
    let line = next();
    assert!(line.contains("a new session"), "{line}");
    writer.append(input("and another")).unwrap();
    let line = next();
    assert!(line.contains("and another"), "{line}");
    assert!(line.contains(&writer.session_id()[..8]), "{line}");

    child.kill().unwrap();
    child.wait().unwrap();
}
