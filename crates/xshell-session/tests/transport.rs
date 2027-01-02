//! A client reaches a remote session host through whatever program its
//! configuration names, not only `ssh`.

// This file uses one of the shared helpers.
#[allow(dead_code)]
mod common;

use common::connect_when_ready;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use tempfile::TempDir;
use xshell_session::{
    ModelBinding, PersistenceMode, SessionClient, SessionCreation, Visibility, set_remote_transport,
};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn model() -> ModelBinding {
    ModelBinding {
        profile_name: Some("local".into()),
        provider: "ollama".into(),
        model: "qwen3:8b".into(),
        base_url: "http://127.0.0.1:11434".into(),
        api_key_env: None,
        api_key_command: false,
        max_history_bytes: None,
        context_tokens: None,
        reserve_output_tokens: None,
        vision: false,
        max_images: None,
        anthropic: Default::default(),
        openai: Default::default(),
        subagents: None,
    }
}

/// The whole path a remote connection takes, with a transport that is not
/// `ssh`: a script that stands for "run this on the other machine" and
/// runs it here. The probe and the session connection both go through it,
/// and it is handed the destination and the remote command as documented.
///
/// One test: the transport is one per process.
#[test]
fn a_session_is_carried_by_the_configured_transport() {
    let temporary = TempDir::new().unwrap();
    let work = temporary.path().canonicalize().unwrap();
    let state = work.join("state");
    let socket = state.join("xshelld.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_xshelld"))
        .arg("--no-user-config")
        .args(["--state-directory", state.to_str().unwrap()])
        .args(["--socket", socket.to_str().unwrap()])
        .args(["--host-alias", "far-side", "--user", "tester"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(child);
    let mut local = connect_when_ready(&socket);
    local
        .create(SessionCreation {
            name: "shared".into(),
            model: model(),
            cwd: work.clone(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();

    // The transport: it knows one destination, records what it was asked
    // to run, and runs xshelld's own command against this daemon.
    let carried = work.join("carried.log");
    let script = work.join("carry");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             [ \"$1\" = --quiet ] || exit 70\n\
             shift\n\
             [ \"$1\" = far ] || {{ echo \"carry: no route to $1\" >&2; exit 71; }}\n\
             shift\n\
             echo \"$*\" >> '{log}'\n\
             [ \"$1\" = xshelld ] || exit 72\n\
             mode=$2\n\
             shift 2\n\
             exec '{xshelld}' \"$mode\" --no-user-config --socket '{socket}' \"$@\"\n",
            log = carried.display(),
            xshelld = env!("CARGO_BIN_EXE_xshelld"),
            socket = socket.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    set_remote_transport(Some(vec![
        script.to_str().unwrap().into(),
        "--quiet".into(),
    ]))
    .unwrap();

    // The read-only probe goes through it.
    let probe = SessionClient::probe_ssh("far").unwrap();
    assert!(format!("{probe:?}").contains("far-side"), "{probe:?}");

    // So does the session connection, which then works as over SSH.
    let mut remote = SessionClient::connect_ssh("far", "transport-test").unwrap();
    assert_eq!(remote.host_alias(), "far-side");
    let names: Vec<String> = remote
        .list()
        .unwrap()
        .into_iter()
        .map(|session| session.name)
        .collect();
    assert_eq!(names, ["shared"]);
    let made = remote
        .create(SessionCreation {
            name: "from-afar".into(),
            model: model(),
            cwd: work.clone(),
            persistence: PersistenceMode::Daemon,
            visibility: Visibility::Fabric,
            history: Vec::new(),
            tools: Default::default(),
            shell: Default::default(),
            skills: Vec::new(),
        })
        .unwrap();
    assert_eq!(made.descriptor.name, "from-afar");
    assert_eq!(local.list().unwrap().len(), 2);
    drop(remote);

    // What the transport was handed: the remote commands, word for word.
    let carried = std::fs::read_to_string(&carried).unwrap();
    assert_eq!(
        carried.lines().collect::<Vec<_>>(),
        ["xshelld probe", "xshelld serve-stdio"]
    );

    // A destination the transport does not know fails, and says so.
    let Err(lost) = SessionClient::connect_ssh("nowhere", "transport-test") else {
        panic!("a destination the transport does not know connected");
    };
    assert!(format!("{lost:#}").contains("\"nowhere\""), "{lost:#}");
    // A destination is never an option, whatever the transport.
    assert!(SessionClient::connect_ssh("-x", "transport-test").is_err());

    set_remote_transport(None).unwrap();
}
