//! The executor's command line: `serve`, `relay` and the hidden `hold`.
//!
//! It is a library module so that more than one program can offer it. The
//! `xshell-executor` program is one. `xshelld` is another, as
//! `xshelld executor ...`, which is how a session host starts its own
//! executor without a second program having to be installed.

use crate::{
    DEFAULT_MAX_COMMANDS, PROTOCOL_VERSION, RELAY_UNREACHABLE, RelayConfig, Request, ServeConfig,
    Server,
};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Subcommand)]
pub enum Mode {
    /// Listen for the session host and run what it asks, as this account.
    Serve {
        /// The socket to listen on.
        #[arg(long)]
        socket: PathBuf,
        /// The account the session host runs under. Only it is served.
        #[arg(long)]
        service_uid: u32,
        /// The most commands to run at once.
        #[arg(long, default_value_t = DEFAULT_MAX_COMMANDS)]
        max_commands: usize,
        /// Exit, ending every running command, once the process with this
        /// pid is no longer this executor's parent. Used by a session host
        /// that starts its own executor.
        #[arg(long, value_name = "PID")]
        exit_with_parent: Option<u32>,
    },
    /// Run one command through an executor and exit with its status.
    Relay {
        /// The executor's socket.
        #[arg(long)]
        socket: PathBuf,
        /// The account that must be serving the socket.
        #[arg(long)]
        expect_uid: u32,
        /// The directory to run the command in.
        #[arg(long)]
        cwd: PathBuf,
        /// The shell to run the command with. Without it the executor
        /// uses the person's own.
        #[arg(long)]
        shell: Option<PathBuf>,
        /// A variable to set for the command, as NAME=VALUE. Repeatable.
        #[arg(long = "env", value_name = "NAME=VALUE")]
        env: Vec<String>,
        /// The session host's id for this call.
        #[arg(long)]
        call_id: Option<String>,
        /// The command line, run as `SHELL -c COMMAND`.
        command: String,
    },
    /// Have an executor open a file and print it: what a session host does
    /// for a read-only tool, for trying by hand.
    #[command(hide = true)]
    Open {
        /// The executor's socket.
        #[arg(long)]
        socket: PathBuf,
        /// The account that must be serving the socket.
        #[arg(long)]
        expect_uid: u32,
        /// The directory the path must stay beneath.
        #[arg(long)]
        root: PathBuf,
        /// The file to open.
        path: String,
    },
    /// Have an executor write standard input as a file: what a session host
    /// does for a write tool, for trying by hand.
    #[command(hide = true)]
    Write {
        /// The executor's socket.
        #[arg(long)]
        socket: PathBuf,
        /// The account that must be serving the socket.
        #[arg(long)]
        expect_uid: u32,
        /// The directory the path must stay beneath.
        #[arg(long)]
        root: PathBuf,
        /// The file to write.
        path: String,
    },
    /// Started by `relay` when a command exits leaving processes running:
    /// holds the connection given as standard input until they have gone.
    #[command(hide = true)]
    Hold,
}

/// Carry out `mode`. `own` is the command line that runs this same set of
/// commands again (the program, and whatever comes before the mode), which
/// a relay uses to start its holder. Returns the status to exit with.
pub fn run(mode: Mode, own: Vec<OsString>) -> Result<i32> {
    match mode {
        Mode::Serve {
            socket,
            service_uid,
            max_commands,
            exit_with_parent,
        } => {
            crate::stop_on_termination();
            Server::bind(ServeConfig {
                socket,
                service_uid,
                max_commands,
                exit_with_parent,
            })?
            .run()?;
            Ok(0)
        }
        Mode::Open {
            socket,
            expect_uid,
            root,
            path,
        } => {
            let opened = crate::open(
                &socket,
                expect_uid,
                &crate::OpenRequest {
                    version: PROTOCOL_VERSION,
                    root,
                    path,
                    kind: xshell_execution::ObjectKind::File,
                },
            )?;
            eprintln!("opened {}", opened.path.display());
            let mut file = std::fs::File::from(opened.descriptor);
            std::io::copy(&mut file, &mut std::io::stdout())?;
            Ok(0)
        }
        Mode::Write {
            socket,
            expect_uid,
            root,
            path,
        } => {
            let session = crate::prepare_write(
                &socket,
                expect_uid,
                &crate::WriteRequest {
                    version: PROTOCOL_VERSION,
                    root,
                    path,
                    must_exist: false,
                },
            )?;
            eprintln!("would write {}", session.report().path.display());
            let mut content = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut content)?;
            let created = session.write(&content)?;
            eprintln!("{}", if created { "created" } else { "replaced" });
            Ok(0)
        }
        Mode::Hold => {
            crate::hold(
                std::io::stdin().lock(),
                std::io::stdout(),
                std::io::stderr(),
                close_output,
            )?;
            Ok(0)
        }
        Mode::Relay {
            socket,
            expect_uid,
            cwd,
            shell,
            env,
            call_id,
            command,
        } => {
            let env = match env.iter().map(|pair| variable(pair)).collect() {
                Ok(env) => env,
                Err(error) => {
                    eprintln!("xshell-executor: {error:#}");
                    return Ok(RELAY_UNREACHABLE);
                }
            };
            Ok(crate::relay(
                &RelayConfig {
                    socket,
                    expect_uid,
                    request: Request {
                        version: PROTOCOL_VERSION,
                        shell,
                        command,
                        cwd,
                        env,
                        call_id,
                    },
                    // The relay exits with the command's status at once;
                    // this program, again, stands for what it left running.
                    holder: (!own.is_empty()).then_some(own),
                },
                std::io::stdin(),
                std::io::stdout(),
                std::io::stderr(),
            ))
        }
    }
}

/// Point standard output and error at `/dev/null`, so whoever reads them
/// sees their end while this process stays.
fn close_output() {
    let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") else {
        return;
    };
    use std::os::fd::AsRawFd;
    for descriptor in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: dup2(2) takes two descriptors and no pointers; `null` is
        // open for the whole call.
        unsafe {
            libc::dup2(null.as_raw_fd(), descriptor);
        }
    }
}

fn variable(pair: &str) -> Result<(String, String)> {
    let (name, value) = pair
        .split_once('=')
        .with_context(|| format!("--env {pair:?} is not NAME=VALUE"))?;
    if name.is_empty() {
        bail!("--env {pair:?} has no name");
    }
    Ok((name.to_owned(), value.to_owned()))
}
