//! `xshell-executor serve` runs as a person and carries out what the
//! session host approved. `xshell-executor relay` is started by the session
//! host to run one command through it. See docs/fabric-executor-design.md.

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use xshell_executor::{
    DEFAULT_MAX_COMMANDS, PROTOCOL_VERSION, RELAY_UNREACHABLE, RelayConfig, Request, ServeConfig,
    Server,
};

#[derive(Debug, Parser)]
#[command(version, about = "Runs the commands a session host approved, as you")]
struct Args {
    #[command(subcommand)]
    command: Mode,
}

#[derive(Debug, Subcommand)]
enum Mode {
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
    /// Started by `relay` when a command exits leaving processes running:
    /// holds the connection given as standard input until they have gone.
    #[command(hide = true)]
    Hold,
}

fn main() -> std::process::ExitCode {
    match run(Args::parse()) {
        Ok(status) => std::process::exit(status),
        Err(error) => {
            eprintln!("xshell-executor: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<i32> {
    match args.command {
        Mode::Serve {
            socket,
            service_uid,
            max_commands,
            exit_with_parent,
        } => {
            xshell_executor::stop_on_termination();
            Server::bind(ServeConfig {
                socket,
                service_uid,
                max_commands,
                exit_with_parent,
            })?
            .run()?;
            Ok(0)
        }
        Mode::Hold => {
            xshell_executor::hold(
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
            Ok(xshell_executor::relay(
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
                    holder: std::env::current_exe().ok(),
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
