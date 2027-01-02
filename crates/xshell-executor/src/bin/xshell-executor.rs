//! `xshell-executor serve` runs as a person and carries out what the
//! session host approved. `xshell-executor relay` is started by the session
//! host to run one command through it. See docs/fabric-executor-design.md.

use clap::Parser;
use xshell_executor::cli::Mode;

#[derive(Debug, Parser)]
#[command(version, about = "Runs the commands a session host approved, as you")]
struct Args {
    #[command(subcommand)]
    command: Mode,
}

fn main() -> std::process::ExitCode {
    let own = std::env::current_exe()
        .map(|program| vec![program.into_os_string()])
        .unwrap_or_default();
    match xshell_executor::cli::run(Args::parse().command, own) {
        Ok(status) => std::process::exit(status),
        Err(error) => {
            eprintln!("xshell-executor: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
