//! An executor and a relay, end to end. Both ends run as the account
//! running the tests, so the executor is told to serve that account.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use xshell_executor::{
    PROTOCOL_VERSION, RELAY_REFUSED, RELAY_UNREACHABLE, RelayConfig, Request, ServeConfig, Server,
    relay, start,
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

#[test]
fn what_a_command_leaves_running_ends_with_it() {
    if root() {
        return;
    }
    let (directory, socket) = executor(own_uid(), 4);
    let pid_file = directory.path().join("pid");
    // The background process holds no pipe of the command's, so the
    // command's exit is reported at once.
    let command = format!(
        "sleep 600 >/dev/null 2>&1 </dev/null & echo $! > {}",
        pid_file.display()
    );
    let ran = run(&socket, own_uid(), request(&command, directory.path()), "");
    assert_eq!(ran.status, 0, "{}", ran.stderr);
    let left: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_for("the background process to end", || !alive(left));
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
