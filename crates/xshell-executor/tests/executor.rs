//! An executor and a relay, end to end. Both ends run as the account
//! running the tests, so the executor is told to serve that account.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use xshell_executor::{
    ExitReport, Frame, OpenRequest, PROTOCOL_VERSION, RELAY_REFUSED, RELAY_UNREACHABLE,
    RelayConfig, Request, ServeConfig, Server, WriteRequest, relay, start,
};

fn own_uid() -> u32 {
    xshell_platform::effective_uid()
}

/// An executor refuses to run as root, so as root there is nothing to test
/// here but that refusal. CI and development machines run these as an
/// ordinary account.
fn root() -> bool {
    if own_uid() == 0 {
        eprintln!("skipped: running as root, and an executor refuses to");
        return true;
    }
    false
}

#[test]
fn an_executor_refuses_to_run_as_root() {
    if own_uid() != 0 {
        return;
    }
    let directory = TempDir::new().unwrap();
    let error = Server::bind(ServeConfig {
        socket: directory.path().join("executor.sock"),
        service_uid: 1,
        max_commands: 1,
        exit_with_parent: None,
    })
    .unwrap_err();
    assert!(format!("{error:#}").contains("as root"), "{error:#}");
}

/// An executor serving `service_uid`, on a socket in a fresh directory.
fn executor(service_uid: u32, max_commands: usize) -> (TempDir, PathBuf) {
    let directory = TempDir::new().unwrap();
    let socket = directory.path().join("executor.sock");
    let server = Server::bind(ServeConfig {
        socket: socket.clone(),
        service_uid,
        max_commands,
        exit_with_parent: None,
    })
    .unwrap();
    std::thread::spawn(move || server.run());
    (directory, socket)
}

fn request(command: &str, cwd: &Path) -> Request {
    Request {
        version: PROTOCOL_VERSION,
        shell: Some("/bin/sh".into()),
        command: command.into(),
        cwd: cwd.into(),
        env: Vec::new(),
        call_id: Some("call_1".into()),
    }
}

struct Ran {
    status: i32,
    stdout: String,
    stderr: String,
}

fn run(socket: &Path, expect_uid: u32, request: Request, stdin: &str) -> Ran {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let status = relay(
        &RelayConfig {
            socket: socket.into(),
            expect_uid,
            request,
            holder: None,
        },
        Cursor::new(stdin.as_bytes().to_vec()),
        &mut stdout,
        &mut stderr,
    );
    Ran {
        status,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: i32) -> bool {
    // A process that was killed and not yet reaped still answers kill(0),
    // so ask ps, which reports zombies as such.
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

#[test]
fn a_command_runs_in_its_directory_and_reports_its_streams_and_status() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let work = directory.path().canonicalize().unwrap();
    let ran = run(
        &socket,
        own_uid(),
        request("pwd; echo problem >&2; exit 7", &work),
        "",
    );
    assert_eq!(ran.status, 7, "{}", ran.stderr);
    assert_eq!(ran.stdout.trim(), work.to_str().unwrap());
    assert_eq!(ran.stderr.trim(), "problem");
}

#[test]
fn standard_input_reaches_the_command() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let ran = run(
        &socket,
        own_uid(),
        request("tr a-z A-Z", directory.path()),
        "quiet words\n",
    );
    assert_eq!(ran.status, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout, "QUIET WORDS\n");
}

#[test]
fn a_signal_is_reported_as_a_shell_status() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let ran = run(
        &socket,
        own_uid(),
        request("kill -TERM $$", directory.path()),
        "",
    );
    assert_eq!(ran.status, 128 + 15, "{}", ran.stderr);
}

#[test]
fn the_command_gets_the_executors_environment_and_only_listed_additions() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    // PATH is the executor's own: the command finds `sh` utilities.
    let mut listed = request("echo \"$TERM|$XSHELL_CALL\"", directory.path());
    listed.env = vec![
        ("TERM".into(), "vt100".into()),
        ("XSHELL_CALL".into(), "c1".into()),
    ];
    let ran = run(&socket, own_uid(), listed, "");
    assert_eq!(ran.status, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout.trim(), "vt100|c1");

    let marker = directory.path().join("ran");
    let mut unlisted = request(&format!("touch {}", marker.display()), directory.path());
    unlisted.env = vec![("LD_PRELOAD".into(), "/tmp/evil.so".into())];
    let ran = run(&socket, own_uid(), unlisted, "");
    assert_eq!(ran.status, RELAY_REFUSED, "{}", ran.stderr);
    assert!(ran.stderr.contains("LD_PRELOAD"), "{}", ran.stderr);
    assert!(!marker.exists(), "a refused request ran");
}

#[test]
fn an_executor_serves_only_the_service_account() {
    if root() {
        return;
    }
    // The executor is told the session host is another account, so this
    // one, connecting, is not it.
    let (directory, socket) = executor(own_uid().wrapping_add(1), 4);
    let marker = directory.path().join("ran");
    let ran = run(
        &socket,
        own_uid(),
        request(&format!("touch {}", marker.display()), directory.path()),
        "",
    );
    assert_eq!(ran.status, RELAY_UNREACHABLE, "{}", ran.stderr);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!marker.exists(), "a command ran for the wrong account");
}

#[test]
fn a_relay_sends_nothing_to_a_socket_another_account_serves() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let marker = directory.path().join("ran");
    // The relay expects another account to be serving this socket.
    let ran = run(
        &socket,
        own_uid().wrapping_add(1),
        request(&format!("touch {}", marker.display()), directory.path()),
        "",
    );
    assert_eq!(ran.status, RELAY_UNREACHABLE);
    assert!(ran.stderr.contains("nothing was sent"), "{}", ran.stderr);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!marker.exists(), "the request was sent anyway");
}

#[test]
fn no_executor_is_an_error_and_not_a_local_run() {
    let directory = TempDir::new().unwrap();
    let marker = directory.path().join("ran");
    let ran = run(
        &directory.path().join("absent.sock"),
        own_uid(),
        request(&format!("touch {}", marker.display()), directory.path()),
        "",
    );
    assert_eq!(ran.status, RELAY_UNREACHABLE);
    assert!(ran.stderr.contains("no executor answers"), "{}", ran.stderr);
    assert!(!marker.exists());
}

#[test]
fn a_missing_directory_is_refused() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let ran = run(
        &socket,
        own_uid(),
        request("true", &directory.path().join("absent")),
        "",
    );
    assert_eq!(ran.status, RELAY_REFUSED, "{}", ran.stderr);
}

#[test]
fn closing_the_connection_ends_the_command_and_everything_it_started() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let pids = directory.path().join("pids");
    // The command starts a background process, records both pids and waits.
    let command = format!(
        "sleep 600 & echo \"$$ $!\" > {pids}.tmp && mv {pids}.tmp {pids}; wait",
        pids = pids.display()
    );
    let stream = start(&RelayConfig {
        socket,
        expect_uid: own_uid(),
        request: request(&command, directory.path()),
        holder: None,
    })
    .unwrap();
    wait_for("the command to record its pids", || pids.exists());
    let recorded = std::fs::read_to_string(&pids).unwrap();
    let recorded: Vec<i32> = recorded
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert!(recorded.iter().all(|pid| alive(*pid)));

    // The session host abandons the command.
    drop(stream);
    wait_for("the command and its child to end", || {
        recorded.iter().all(|pid| !alive(*pid))
    });
}

fn recorded_pid(file: &Path) -> i32 {
    wait_for("a pid to be recorded", || {
        std::fs::read_to_string(file).is_ok_and(|text| text.trim().parse::<i32>().is_ok())
    });
    std::fs::read_to_string(file)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// A process a command leaves running, holding none of its output, stays
/// for as long as the connection does: the exit is reported as lingering,
/// then that no more output will come, and closing the connection ends it.
#[test]
fn what_a_command_leaves_running_lives_until_the_connection_closes() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let pid_file = directory.path().join("pid");
    let command = format!(
        "sleep 600 >/dev/null 2>&1 </dev/null & echo $! > {}; exit 4",
        pid_file.display()
    );
    let stream = start(&RelayConfig {
        socket,
        expect_uid: own_uid(),
        request: request(&command, directory.path()),
        holder: None,
    })
    .unwrap();
    let mut frames = Vec::new();
    while !frames.contains(&Frame::OutputEnd) {
        frames.push(
            Frame::read(&stream)
                .unwrap()
                .expect("the connection closed early"),
        );
    }
    assert!(
        frames.contains(&Frame::Exit(ExitReport {
            code: Some(4),
            signal: None,
            lingering: true,
        })),
        "{frames:?}"
    );
    let left = recorded_pid(&pid_file);
    assert!(alive(left));
    drop(stream);
    wait_for("the process left running to end", || !alive(left));
}

/// When the last process a command left running exits by itself, the
/// executor closes the connection, and output it wrote late still arrives.
#[test]
fn a_lingering_command_ends_when_what_it_left_running_does() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let started = Instant::now();
    let ran = run(
        &socket,
        own_uid(),
        request("(sleep 1; echo late) & echo early", directory.path()),
        "",
    );
    assert_eq!(ran.status, 0, "{}", ran.stderr);
    assert_eq!(ran.stdout, "early\nlate\n");
    assert!(started.elapsed() >= Duration::from_millis(900));
}

/// The relay program exits with the command's status at once and leaves a
/// holder in its own process group. Ending that group, as the session host
/// does when a turn ends, ends what the command left running.
#[test]
fn the_relay_hands_lingering_processes_to_a_holder_in_its_group() {
    use std::os::unix::process::CommandExt;
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let pid_file = directory.path().join("pid");
    let mut relay = Command::new(env!("CARGO_BIN_EXE_xshell-executor"));
    relay
        .args(["relay", "--socket"])
        .arg(&socket)
        .args(["--expect-uid", &own_uid().to_string(), "--cwd"])
        .arg(directory.path())
        .arg(format!(
            "sleep 600 >/dev/null 2>&1 </dev/null & echo $! > {}; exit 5",
            pid_file.display()
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let relay = relay.spawn().unwrap();
    let group = relay.id() as libc::pid_t;
    // The relay's exit and the end of its output both arrive, although the
    // process it started is still running.
    let output = relay.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let left = recorded_pid(&pid_file);
    assert!(alive(left));
    // SAFETY: kill(2) takes no pointers; signal 0 only checks the group.
    let held = unsafe { libc::kill(-group, 0) };
    assert_eq!(held, 0, "no holder in the group");

    // SAFETY: kill(2) takes no pointers; the group is the relay's own,
    // which this test created and whose holder still occupies it.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
    wait_for("the process left running to end", || !alive(left));
}

#[test]
fn commands_over_the_limit_are_refused_until_one_ends() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 1);
    let held = start(&RelayConfig {
        socket: socket.clone(),
        expect_uid: own_uid(),
        request: request("sleep 600", directory.path()),
        holder: None,
    })
    .unwrap();
    // The first command has started once its `Started` frame arrives.
    let mut first = [0_u8; 1];
    (&held).read_exact(&mut first).unwrap();
    assert_eq!(first[0], b'S');

    let ran = run(&socket, own_uid(), request("true", directory.path()), "");
    assert_eq!(ran.status, RELAY_REFUSED, "{}", ran.stderr);

    drop(held);
    wait_for("the limit to free up", || {
        run(&socket, own_uid(), request("true", directory.path()), "").status == 0
    });
}

#[test]
fn a_second_executor_does_not_take_over_a_served_socket() {
    if root() {
        return;
    }
    let (_directory, socket) = executor(own_uid(), 4);
    let error = Server::bind(ServeConfig {
        socket,
        service_uid: own_uid(),
        max_commands: 4,
        exit_with_parent: None,
    })
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("already serving"),
        "{error:#}"
    );
}

/// F18 holds through an executor: a token in the executor's environment is
/// not handed to the commands it runs, and the person's own shell is used
/// when the request names none.
#[test]
fn a_command_gets_the_agent_allowlist_from_the_executors_environment() {
    if root() {
        return;
    }
    let directory = TempDir::new().unwrap();
    let socket = directory.path().join("executor.sock");
    let mut executor = Command::new(env!("CARGO_BIN_EXE_xshell-executor"))
        .args(["serve", "--socket"])
        .arg(&socket)
        .args(["--service-uid", &own_uid().to_string()])
        .env("EXECUTOR_TEST_TOKEN", "secret")
        .env("HOME", directory.path())
        .env("SHELL", "/bin/sh")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the executor's socket", || socket.exists());
    let mut unnamed = request(
        "echo \"${EXECUTOR_TEST_TOKEN:-absent}|$HOME|$0\"",
        directory.path(),
    );
    unnamed.shell = None;
    let ran = run(&socket, own_uid(), unnamed, "");
    executor.kill().unwrap();
    executor.wait().unwrap();
    assert_eq!(ran.status, 0, "{}", ran.stderr);
    assert_eq!(
        ran.stdout.trim(),
        format!("absent|{}|/bin/sh", directory.path().display())
    );
}

#[test]
fn the_relay_binary_exits_with_the_commands_status() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let output = Command::new(env!("CARGO_BIN_EXE_xshell-executor"))
        .args(["relay", "--socket"])
        .arg(&socket)
        .args(["--expect-uid", &own_uid().to_string(), "--cwd"])
        .arg(directory.path())
        .args(["--env", "TERM=dumb", "echo $TERM; exit 3"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "dumb\n");
}

#[test]
fn killing_the_relay_ends_the_command() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let pid_file = directory.path().join("pid");
    let mut relay = Command::new(env!("CARGO_BIN_EXE_xshell-executor"))
        .args(["relay", "--socket"])
        .arg(&socket)
        .args(["--expect-uid", &own_uid().to_string(), "--cwd"])
        .arg(directory.path())
        .arg(format!("echo $$ > {}; exec sleep 600", pid_file.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the command to record its pid", || {
        std::fs::read_to_string(&pid_file).is_ok_and(|text| text.trim().parse::<i32>().is_ok())
    });
    let command: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(command));
    relay.kill().unwrap();
    relay.wait().unwrap();
    wait_for("the command to end", || !alive(command));
}

/// A stopped executor does not leave its commands running unsupervised:
/// asked to terminate, or once the parent it was started for has gone, it
/// ends them and exits.
#[test]
fn a_stopping_executor_ends_its_commands() {
    if root() {
        return;
    }
    for orphan in [false, true] {
        let directory = TempDir::new().unwrap();
        let socket = directory.path().join("executor.sock");
        let pid_file = directory.path().join("pid");
        let mut serve = Command::new(env!("CARGO_BIN_EXE_xshell-executor"));
        serve
            .args(["serve", "--socket"])
            .arg(&socket)
            .args(["--service-uid", &own_uid().to_string()])
            .stdin(Stdio::null());
        if orphan {
            // A parent that is not this process: the executor is an orphan
            // from the start.
            serve.args(["--exit-with-parent", "1"]);
        }
        let mut executor = serve.spawn().unwrap();
        if orphan {
            let status = executor.wait().unwrap();
            assert!(status.success(), "{status:?}");
            continue;
        }
        wait_for("the executor's socket", || socket.exists());
        let stream = start(&RelayConfig {
            socket,
            expect_uid: own_uid(),
            request: request(
                &format!("echo $$ > {}; exec sleep 600", pid_file.display()),
                directory.path(),
            ),
            holder: None,
        })
        .unwrap();
        wait_for("the command to record its pid", || {
            std::fs::read_to_string(&pid_file).is_ok_and(|text| text.trim().parse::<i32>().is_ok())
        });
        let command: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: kill(2) takes no pointers; the pid is the executor this
        // test started and still holds.
        unsafe {
            libc::kill(executor.id() as libc::pid_t, libc::SIGTERM);
        }
        let status = executor.wait().unwrap();
        assert!(status.success(), "{status:?}");
        wait_for("the command to end", || !alive(command));
        drop(stream);
    }
}

fn open_request(root: &Path, path: &str, kind: xshell_execution::ObjectKind) -> OpenRequest {
    OpenRequest {
        version: PROTOCOL_VERSION,
        root: root.into(),
        path: path.into(),
        kind,
    }
}

/// What opening `path` gives, as text: the resolved path, or the error.
fn outcome(result: anyhow::Result<xshell_execution::Opened>) -> String {
    match result {
        Ok(opened) => format!("opened {}", opened.path.display()),
        Err(error) => format!("error: {error:#}"),
    }
}

/// An executor opens a file by the confined walk and hands over the open
/// descriptor: the session host reads from it, and is told the path the
/// walk took.
#[test]
fn an_executor_opens_a_file_and_hands_over_the_descriptor() {
    use xshell_execution::ObjectKind;
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let work = directory.path().canonicalize().unwrap();
    std::fs::create_dir(work.join("notes")).unwrap();
    std::fs::write(work.join("notes/a.txt"), "first line\n").unwrap();
    std::os::unix::fs::symlink("notes/a.txt", work.join("link")).unwrap();

    let opened = xshell_executor::open(
        &socket,
        own_uid(),
        &open_request(&work, "link", ObjectKind::File),
    )
    .unwrap();
    // The path is the one the walk took, through the link.
    assert_eq!(opened.path, work.join("notes/a.txt"));
    let (kind, identity) = xshell_execution::inspect_descriptor(&opened.descriptor).unwrap();
    assert_eq!(kind, Some(ObjectKind::File));
    assert!(opened.identities.contains(&identity));
    let mut content = String::new();
    std::fs::File::from(opened.descriptor)
        .read_to_string(&mut content)
        .unwrap();
    assert_eq!(content, "first line\n");

    let listed = xshell_executor::open(
        &socket,
        own_uid(),
        &open_request(&work, "notes", ObjectKind::Directory),
    )
    .unwrap();
    assert_eq!(listed.path, work.join("notes"));
}

/// Through an executor a path resolves, or fails, exactly as it does when
/// the session host opens it itself: the same path, or the same message.
#[test]
fn opening_through_an_executor_matches_opening_directly() {
    use xshell_execution::{FileOpener, ObjectKind};
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let work = directory.path().canonicalize().unwrap().join("work");
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::write(work.join("sub/file"), "x").unwrap();
    std::fs::write(work.parent().unwrap().join("outside"), "secret").unwrap();
    std::os::unix::fs::symlink("../outside", work.join("escape")).unwrap();
    std::os::unix::fs::symlink(
        work.parent().unwrap().join("outside"),
        work.join("absolute"),
    )
    .unwrap();
    std::os::unix::fs::symlink("sub", work.join("inside")).unwrap();
    std::os::unix::fs::symlink("loop", work.join("loop")).unwrap();

    for (path, kind) in [
        ("sub/file", ObjectKind::File),
        ("inside/file", ObjectKind::File),
        ("./sub/../sub/file", ObjectKind::File),
        ("sub", ObjectKind::Directory),
        // Refused, each for its own reason.
        ("../outside", ObjectKind::File),
        ("escape", ObjectKind::File),
        ("absolute", ObjectKind::File),
        ("/etc/hostname", ObjectKind::File),
        ("missing", ObjectKind::File),
        ("loop", ObjectKind::File),
        ("sub", ObjectKind::File),
        ("sub/file", ObjectKind::Directory),
        ("", ObjectKind::File),
    ] {
        let direct = outcome(xshell_execution::DirectOpener.open(&work, path, kind));
        let through = outcome(xshell_executor::open(
            &socket,
            own_uid(),
            &open_request(&work, path, kind),
        ));
        assert_eq!(through, direct, "{path:?} as {kind:?}");
    }
    // The escapes above were refused, not opened.
    let escaped = outcome(xshell_executor::open(
        &socket,
        own_uid(),
        &open_request(&work, "escape", ObjectKind::File),
    ));
    assert!(escaped.starts_with("error:"), "{escaped}");
}

#[test]
fn an_executor_opens_files_only_for_the_service_account() {
    use xshell_execution::ObjectKind;
    if root() {
        return;
    }
    // The executor is told the session host is another account.
    let (directory, socket) = executor(own_uid().wrapping_add(1), 4);
    std::fs::write(directory.path().join("file"), "x").unwrap();
    let refused = xshell_executor::open(
        &socket,
        own_uid(),
        &open_request(directory.path(), "file", ObjectKind::File),
    );
    assert!(refused.is_err());

    // And a session host sends nothing to a socket another account serves.
    let (directory, socket) = executor(own_uid(), 4);
    let error = xshell_executor::open(
        &socket,
        own_uid().wrapping_add(1),
        &open_request(directory.path(), "file", ObjectKind::File),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("nothing was sent"),
        "{error:#}"
    );

    // A request from another protocol version is refused, not guessed at.
    let mut other = open_request(directory.path(), "file", ObjectKind::File);
    other.version = PROTOCOL_VERSION + 1;
    let error = xshell_executor::open(&socket, own_uid(), &other).unwrap_err();
    assert!(
        format!("{error:#}").contains("executor protocol"),
        "{error:#}"
    );
}

fn write_request(root: &Path, path: &str, must_exist: bool) -> WriteRequest {
    WriteRequest {
        version: PROTOCOL_VERSION,
        root: root.into(),
        path: path.into(),
        must_exist,
    }
}

/// An executor resolves a write, reports where it would land without
/// changing anything, holds it, and writes only when told to. Dropped, it
/// changes nothing.
#[test]
fn an_executor_holds_a_write_until_told_and_changes_nothing_if_dropped() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let work = directory.path().canonicalize().unwrap();

    // Prepared, with directories that do not exist yet.
    let held = xshell_executor::prepare_write(
        &socket,
        own_uid(),
        &write_request(&work, "a/b/new.txt", false),
    )
    .unwrap();
    assert_eq!(held.report().path, work.join("a/b/new.txt"));
    assert!(!held.report().exists);
    assert!(
        !work.join("a").exists(),
        "preparing a write created something"
    );
    // The session host decided against it.
    drop(held);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !work.join("a").exists(),
        "a dropped write changed something"
    );

    // Prepared again, and carried out: more than one frame of content.
    let content = "line of text\n".repeat(200_000);
    let held = xshell_executor::prepare_write(
        &socket,
        own_uid(),
        &write_request(&work, "a/b/new.txt", false),
    )
    .unwrap();
    assert!(
        held.write(content.as_bytes()).unwrap(),
        "the file was not created"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("a/b/new.txt")).unwrap(),
        content
    );

    // Replacing it says so.
    let held = xshell_executor::prepare_write(
        &socket,
        own_uid(),
        &write_request(&work, "a/b/new.txt", false),
    )
    .unwrap();
    assert!(held.report().exists);
    assert!(!held.write(b"short").unwrap());
    assert_eq!(
        std::fs::read_to_string(work.join("a/b/new.txt")).unwrap(),
        "short"
    );
}

/// A change in place: the executor sends the text, and writes what comes
/// back in place of the file, keeping its mode.
#[test]
fn an_executor_changes_a_file_in_place() {
    use std::os::unix::fs::PermissionsExt;
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let work = directory.path().canonicalize().unwrap();
    let file = work.join("script.sh");
    std::fs::write(&file, "echo old\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();

    let mut held = xshell_executor::prepare_write(
        &socket,
        own_uid(),
        &write_request(&work, "script.sh", true),
    )
    .unwrap();
    assert!(held.report().exists && held.report().must_exist);
    let text = held.read_existing().unwrap();
    assert_eq!(text, "echo old\n");
    held.replace_existing(&text.replace("old", "new")).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "echo new\n");
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o750
    );
}

/// What was resolved is what is written. A file that appears while a write
/// to a new path is held is not replaced, and a write resolves or is
/// refused through an executor exactly as directly.
#[test]
fn a_held_write_lands_where_it_was_resolved_or_not_at_all() {
    use xshell_execution::FileOpener;
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let work = directory.path().canonicalize().unwrap().join("work");
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::write(work.join("sub/file"), "x").unwrap();
    std::fs::write(work.parent().unwrap().join("outside"), "keep").unwrap();
    std::os::unix::fs::symlink("../outside", work.join("escape")).unwrap();
    std::os::unix::fs::symlink("sub/file", work.join("link")).unwrap();

    let held =
        xshell_executor::prepare_write(&socket, own_uid(), &write_request(&work, "fresh", false))
            .unwrap();
    // Something else creates the file during the wait for approval.
    std::fs::write(work.join("fresh"), "someone else's").unwrap();
    assert!(held.write(b"mine").is_err());
    assert_eq!(
        std::fs::read_to_string(work.join("fresh")).unwrap(),
        "someone else's"
    );

    let outcome = |result: anyhow::Result<Box<dyn xshell_execution::WriteSession>>| match result {
        Ok(session) => format!("would write {}", session.report().path.display()),
        Err(error) => format!("error: {error:#}"),
    };
    for (path, must_exist) in [
        ("sub/new", false),
        ("sub/file", false),
        ("sub/file", true),
        ("deep/er/new", false),
        // Refused, each for its own reason.
        ("../outside", false),
        ("escape", false),
        ("link", false),
        ("sub", false),
        ("missing", true),
        ("deep/missing", true),
        ("/etc/xshell-test", false),
        ("", false),
    ] {
        let direct = outcome(xshell_execution::DirectOpener.prepare_write(&work, path, must_exist));
        let through = outcome(xshell_executor::prepare_write(
            &socket,
            own_uid(),
            &write_request(&work, path, must_exist),
        ));
        assert_eq!(through, direct, "{path:?}, must exist: {must_exist}");
    }
    // Nothing outside the root was touched.
    assert_eq!(
        std::fs::read_to_string(work.parent().unwrap().join("outside")).unwrap(),
        "keep"
    );
}

#[test]
fn an_executor_writes_files_only_for_the_service_account() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid().wrapping_add(1), 4);
    let refused = xshell_executor::prepare_write(
        &socket,
        own_uid(),
        &write_request(directory.path(), "file", false),
    );
    assert!(refused.is_err());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!directory.path().join("file").exists());

    let (directory, socket) = executor(own_uid(), 4);
    let error = xshell_executor::prepare_write(
        &socket,
        own_uid().wrapping_add(1),
        &write_request(directory.path(), "file", false),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("nothing was sent"),
        "{error:#}"
    );
}
