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
    /// The command line to hand the connection to (with `hold` added) when
    /// the command exits leaving processes running, so that [`relay`] can
    /// return the command's status at once while something still stands
    /// for those processes. Without one, [`relay`] itself stays until the
    /// last of them has gone.
    pub holder: Option<Vec<std::ffi::OsString>>,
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
            Ok(Some(Frame::Exit(report))) if !report.lingering => return report.status(),
            Ok(Some(Frame::Exit(report))) => {
                // The command left processes running. Its status is known
                // now; they are held by whatever keeps this connection
                // open, and end when it closes.
                match &config.holder {
                    Some(holder) => {
                        if let Err(error) = hand_over(holder, &stream) {
                            let _ = writeln!(stderr, "xshell-executor: {error:#}");
                        }
                    }
                    None => {
                        let _ = hold(&stream, &mut stdout, &mut stderr, || {});
                    }
                }
                return report.status();
            }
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

/// Start `holder hold` with the connection as its standard input and this
/// process's standard output and error, and leave it running.
fn hand_over(holder: &[std::ffi::OsString], stream: &UnixStream) -> Result<()> {
    let (program, leading) = holder
        .split_first()
        .context("no program to hold the connection")?;
    let connection: std::os::fd::OwnedFd = stream.try_clone()?.into();
    std::process::Command::new(program)
        .args(leading)
        .arg("hold")
        .stdin(std::process::Stdio::from(connection))
        .spawn()
        .with_context(|| {
            format!(
                "cannot start {} to hold the connection",
                std::path::Path::new(program).display()
            )
        })?;
    Ok(())
}

/// Stand for the processes a command left running: copy what they still
/// write, call `output_ended` once nothing holds their output any longer,
/// and return when the executor closes the connection, which it does when
/// the last of them exits. Ending the holder closes the connection, and the
/// executor then ends them.
pub fn hold(
    connection: impl Read,
    mut stdout: impl Write,
    mut stderr: impl Write,
    output_ended: impl FnOnce(),
) -> Result<()> {
    let mut connection = connection;
    let mut output_ended = Some(output_ended);
    loop {
        match Frame::read(&mut connection)? {
            Some(Frame::Output(bytes)) => {
                let _ = stdout.write_all(&bytes).and_then(|()| stdout.flush());
            }
            Some(Frame::Error(bytes)) => {
                let _ = stderr.write_all(&bytes).and_then(|()| stderr.flush());
            }
            Some(Frame::OutputEnd) => {
                if let Some(ended) = output_ended.take() {
                    ended();
                }
            }
            Some(_) => {}
            None => return Ok(()),
        }
    }
}

/// Have the executor at `socket`, which `expect_uid` must be serving, open
/// an object for a read-only tool, and take the open descriptor it hands
/// over. The descriptor is checked before it is returned: it must be an
/// object of the kind asked for, and the one the executor's report names.
/// An error's message is the tool's own when the executor could not open
/// the path.
pub fn open(
    socket: &std::path::Path,
    expect_uid: u32,
    request: &crate::OpenRequest,
) -> Result<xshell_execution::Opened> {
    let stream = UnixStream::connect(socket).with_context(|| {
        format!(
            "no executor answers at {} (is xshell-executor running for uid {expect_uid}?)",
            socket.display()
        )
    })?;
    let peer = xshell_platform::peer_uid(&stream)
        .with_context(|| format!("cannot identify who serves {}", socket.display()))?;
    if peer != expect_uid {
        bail!(
            "{} is served by uid {peer}, not by uid {expect_uid}; nothing was sent to it",
            socket.display()
        );
    }
    Frame::Open(request.clone()).write(&stream)?;
    // The descriptor comes with the first byte of the answer.
    let mut first = vec![0_u8; 64 * 1024];
    let (read, descriptor) = xshell_platform::passing::receive_with_descriptor(&stream, &mut first)
        .context("cannot read the executor's answer")?;
    first.truncate(read);
    let frame = Frame::read(std::io::Cursor::new(first).chain(&stream))?
        .context("the executor closed the connection without answering")?;
    match frame {
        Frame::Opened(report) => {
            let descriptor =
                descriptor.context("the executor reported an open object but sent none")?;
            let (kind, identity) = xshell_execution::inspect_descriptor(&descriptor)?;
            if kind != Some(request.kind) {
                bail!("the executor sent an object of another kind than was asked for");
            }
            if !report.identities.contains(&identity) {
                bail!("the executor sent an object its own report does not name");
            }
            Ok(xshell_execution::Opened {
                descriptor,
                path: report.path,
                identities: report.identities,
            })
        }
        Frame::Refused(message) => Err(anyhow::anyhow!(message)),
        _ => bail!("unexpected answer from the executor"),
    }
}

/// Connect to the executor at `socket`, which `expect_uid` must be serving.
/// Nothing is sent to a socket another account serves.
fn connect(socket: &std::path::Path, expect_uid: u32) -> Result<UnixStream> {
    let stream = UnixStream::connect(socket).with_context(|| {
        format!(
            "no executor answers at {} (is xshell-executor running for uid {expect_uid}?)",
            socket.display()
        )
    })?;
    let peer = xshell_platform::peer_uid(&stream)
        .with_context(|| format!("cannot identify who serves {}", socket.display()))?;
    if peer != expect_uid {
        bail!(
            "{} is served by uid {peer}, not by uid {expect_uid}; nothing was sent to it",
            socket.display()
        );
    }
    Ok(stream)
}

/// A write an executor resolved and is holding, on this connection, until
/// it is told to write. Dropping this closes the connection, and the
/// executor then changes nothing.
#[derive(Debug)]
struct RemoteWrite {
    stream: UnixStream,
    report: xshell_execution::WriteReport,
}

impl RemoteWrite {
    fn send_content(&self, bytes: &[u8]) -> Result<()> {
        for chunk in bytes.chunks(64 * 1024) {
            Frame::Input(chunk.to_vec()).write(&self.stream)?;
        }
        Ok(())
    }

    /// The executor's next answer, with a refusal as the error it names.
    fn answer(&self) -> Result<Frame> {
        match Frame::read(&self.stream)?
            .context("the executor closed the connection before the write was done")?
        {
            Frame::Refused(message) => Err(anyhow::anyhow!(message)),
            frame => Ok(frame),
        }
    }
}

impl xshell_execution::WriteSession for RemoteWrite {
    fn report(&self) -> &xshell_execution::WriteReport {
        &self.report
    }

    fn write(self: Box<Self>, bytes: &[u8]) -> Result<bool> {
        self.send_content(bytes)?;
        Frame::WriteAll.write(&self.stream)?;
        match self.answer()? {
            Frame::Written { created } => Ok(created),
            _ => bail!("unexpected answer from the executor"),
        }
    }

    fn read_existing(&mut self) -> Result<String> {
        Frame::ReadExisting.write(&self.stream)?;
        let mut bytes = Vec::new();
        loop {
            match self.answer()? {
                Frame::Output(chunk) => {
                    if bytes.len() + chunk.len() > xshell_execution::MAX_EDIT_BYTES {
                        bail!("the executor sent more than a file may hold for a change");
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Frame::ExistingEnd => break,
                _ => bail!("unexpected answer from the executor"),
            }
        }
        String::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!("the executor sent text that is not UTF-8"))
    }

    fn replace_existing(self: Box<Self>, text: &str) -> Result<()> {
        self.send_content(text.as_bytes())?;
        Frame::ReplaceAll.write(&self.stream)?;
        match self.answer()? {
            Frame::Written { .. } => Ok(()),
            _ => bail!("unexpected answer from the executor"),
        }
    }
}

/// Have the executor at `socket`, which `expect_uid` must be serving,
/// resolve where a write would land and hold it. Nothing is changed until
/// the returned session is told to write; dropping it changes nothing. An
/// error's message is the tool's own when the executor could not resolve
/// the path.
pub fn prepare_write(
    socket: &std::path::Path,
    expect_uid: u32,
    request: &crate::WriteRequest,
) -> Result<Box<dyn xshell_execution::WriteSession>> {
    let stream = connect(socket, expect_uid)?;
    Frame::PrepareWrite(request.clone()).write(&stream)?;
    match Frame::read(&stream)?.context("the executor closed the connection without answering")? {
        Frame::WritePrepared(report) => {
            if report.must_exist != request.must_exist {
                bail!("the executor prepared another kind of write than was asked for");
            }
            Ok(Box::new(RemoteWrite { stream, report }))
        }
        Frame::Refused(message) => Err(anyhow::anyhow!(message)),
        _ => bail!("unexpected answer from the executor"),
    }
}
