//! The session host's side: connect to a person's executor, check who
//! serves it, send one request and copy the streams.

use crate::protocol::{Frame, Request};
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

/// The relay's exit status when no executor could be used: none answered,
/// the wrong account served the socket, or the connection was lost before
/// the command's exit was reported.
pub const RELAY_UNREACHABLE: i32 = 125;

/// The relay's exit status when the executor refused the request.
pub const RELAY_REFUSED: i32 = 126;

#[derive(Debug, Clone)]
pub struct RelayConfig {
    /// The executor's socket.
    pub socket: PathBuf,
    /// The account that must be serving it: the session's owner.
    pub expect_uid: u32,
    pub request: Request,
}

/// Connect to the executor at `config.socket`, check that the expected
/// account serves it, and send the request. Nothing is sent to a socket
/// another account serves.
pub fn start(config: &RelayConfig) -> Result<UnixStream> {
    let stream = UnixStream::connect(&config.socket).with_context(|| {
        format!(
            "no executor answers at {} (is xshell-executor running for uid {}?)",
            config.socket.display(),
            config.expect_uid
        )
    })?;
    let peer = xshell_platform::peer_uid(&stream)
        .with_context(|| format!("cannot identify who serves {}", config.socket.display()))?;
    if peer != config.expect_uid {
        bail!(
            "{} is served by uid {peer}, not by uid {}; nothing was sent to it",
            config.socket.display(),
            config.expect_uid
        );
    }
    Frame::Request(config.request.clone()).write(&stream)?;
    Ok(stream)
}

/// Run one command through an executor: `stdin` goes to the command, its
/// output to `stdout` and `stderr`. Returns the status to exit with: the
/// command's own, or [`RELAY_UNREACHABLE`] or [`RELAY_REFUSED`], with the
/// reason written to `stderr`.
pub fn relay(
    config: &RelayConfig,
    stdin: impl Read + Send + 'static,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> i32 {
    let stream = match start(config) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = writeln!(stderr, "xshell-executor: {error:#}");
            return RELAY_UNREACHABLE;
        }
    };
    if let Ok(writer) = stream.try_clone() {
        std::thread::spawn(move || forward_input(stdin, &writer));
    }
    loop {
        match Frame::read(&stream) {
            Ok(Some(Frame::Started { .. })) => {}
            Ok(Some(Frame::Output(bytes))) => {
                let _ = stdout.write_all(&bytes).and_then(|()| stdout.flush());
            }
            Ok(Some(Frame::Error(bytes))) => {
                let _ = stderr.write_all(&bytes).and_then(|()| stderr.flush());
            }
            Ok(Some(Frame::Exit(report))) => return report.status(),
            Ok(Some(Frame::Refused(message))) => {
                let _ = writeln!(stderr, "xshell-executor: refused: {message}");
                return RELAY_REFUSED;
            }
            Ok(Some(_)) => {
                let _ = writeln!(
                    stderr,
                    "xshell-executor: unexpected frame from the executor"
                );
                return RELAY_UNREACHABLE;
            }
            Ok(None) => {
                let _ = writeln!(
                    stderr,
                    "xshell-executor: the executor closed the connection before the command's \
                     exit was reported"
                );
                return RELAY_UNREACHABLE;
            }
            Err(error) => {
                let _ = writeln!(stderr, "xshell-executor: {error:#}");
                return RELAY_UNREACHABLE;
            }
        }
    }
}

/// Send `stdin` to the executor as input frames, then its end.
fn forward_input(mut stdin: impl Read, writer: &UnixStream) {
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        match stdin.read(&mut buffer) {
            Ok(0) => {
                let _ = Frame::InputEnd.write(writer);
                return;
            }
            Ok(read) => {
                if Frame::Input(buffer[..read].to_vec()).write(writer).is_err() {
                    return;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => {
                let _ = Frame::InputEnd.write(writer);
                return;
            }
        }
    }
}
