//! The frames an executor and a relay exchange.
//!
//! A frame is one tag byte, a four-byte big-endian length and that many
//! bytes. One connection carries one command: a request, then input one way
//! and output the other, then an exit report. Closing the connection
//! abandons the command.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::PathBuf;

/// The protocol this build speaks. A request with another version is
/// refused.
pub const PROTOCOL_VERSION: u32 = 4;

/// The most bytes one frame may carry.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// The most variables a request may set.
pub const MAX_VARIABLES: usize = 64;

/// What to run. Sent once, first, by the relay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u32,
    /// The shell to run the command with, as `shell -c command`. Without
    /// one the executor uses its own `SHELL`, which is the person's, and
    /// `/bin/sh` when that is unset.
    #[serde(default)]
    pub shell: Option<PathBuf>,
    pub command: String,
    /// The directory to run in. The executor enters it; the session host
    /// may not be able to.
    pub cwd: PathBuf,
    /// Variables to set over the executor's own environment. Only names
    /// [`permitted_variable`] accepts.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// The session host's id for this call, for the executor's records.
    #[serde(default)]
    pub call_id: Option<String>,
}

/// An object to open for a read-only tool. Sent first, in place of a
/// [`Request`]. The executor opens it by the confined walk and answers with
/// [`Frame::Opened`], the open descriptor travelling with that frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OpenRequest {
    pub version: u32,
    /// The directory the path must stay beneath.
    pub root: PathBuf,
    /// The path as the tool call gave it.
    pub path: String,
    pub kind: xshell_execution::ObjectKind,
}

/// What the executor opened: the path the walk took and the identities it
/// passed. The descriptor itself comes with the frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OpenedReport {
    pub path: PathBuf,
    pub identities: Vec<(u64, u64)>,
}

/// A file to write. Sent first, in place of a [`Request`]. The executor
/// resolves where the write would land and answers with
/// [`Frame::WritePrepared`], changing nothing. It then holds what it
/// resolved, on this connection, until it is told to write or the
/// connection closes: what the session host decides about in the meantime
/// is what is written.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WriteRequest {
    pub version: u32,
    /// The directory the path must stay beneath.
    pub root: PathBuf,
    /// The path as the tool call gave it.
    pub path: String,
    /// Whether the file has to exist already: a change in place.
    pub must_exist: bool,
}

/// How a command ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExitReport {
    /// The exit status, when the command exited.
    pub code: Option<i32>,
    /// The signal that ended it, when one did.
    pub signal: Option<i32>,
    /// The command left processes running in its group. The connection
    /// stays open for as long as they run: output they still produce
    /// follows, and closing the connection ends them.
    #[serde(default)]
    pub lingering: bool,
}

impl ExitReport {
    /// The status a shell would report: the exit status, or 128 plus the
    /// signal's number.
    pub fn status(self) -> i32 {
        match (self.code, self.signal) {
            (Some(code), _) => code,
            (None, Some(signal)) => 128 + signal,
            (None, None) => 1,
        }
    }
}

/// Whether a request may set the variable `name`. A command otherwise gets
/// the agent allowlist drawn from the executor's environment, which is the
/// person's own; the session host's environment never reaches it.
pub fn permitted_variable(name: &str) -> bool {
    matches!(name, "TERM" | "LANG" | "COLUMNS" | "LINES" | "NO_COLOR")
        || name.starts_with("LC_")
        || name.starts_with("XSHELL_")
}

/// One frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// Relay to executor: what to run.
    Request(Request),
    /// Relay to executor: bytes for the command's standard input.
    Input(Vec<u8>),
    /// Relay to executor: the end of the command's standard input.
    InputEnd,
    /// Executor to relay: the command started, as this process.
    Started { pid: u32 },
    /// Executor to relay: bytes from the command's standard output.
    Output(Vec<u8>),
    /// Executor to relay: bytes from the command's standard error.
    Error(Vec<u8>),
    /// Executor to relay: the command ended.
    Exit(ExitReport),
    /// Executor to relay: nothing was run, and why.
    Refused(String),
    /// Executor to relay, after a lingering exit: nothing holds the
    /// command's output any longer, so no more will come.
    OutputEnd,
    /// Session host to executor: an object to open.
    Open(OpenRequest),
    /// Executor to session host: the object is open. The descriptor is
    /// attached to this frame's first byte.
    Opened(OpenedReport),
    /// Session host to executor: a file to write.
    PrepareWrite(WriteRequest),
    /// Executor to session host: where the write would land. Nothing has
    /// changed.
    WritePrepared(xshell_execution::WriteReport),
    /// Session host to executor: write the [`Frame::Input`] sent since the
    /// write was prepared as the file.
    WriteAll,
    /// Session host to executor: send the existing file's text, as
    /// [`Frame::Output`] frames ended by [`Frame::ExistingEnd`].
    ReadExisting,
    /// Executor to session host: the end of the existing file's text.
    ExistingEnd,
    /// Session host to executor: write the [`Frame::Input`] sent since the
    /// text was read in place of the existing file.
    ReplaceAll,
    /// Executor to session host: the file is written.
    Written { created: bool },
}

#[derive(Serialize, Deserialize)]
struct StartedBody {
    pid: u32,
}

#[derive(Serialize, Deserialize)]
struct WrittenBody {
    created: bool,
}

#[derive(Serialize, Deserialize)]
struct RefusedBody {
    message: String,
}

impl Frame {
    fn parts(&self) -> Result<(u8, Vec<u8>)> {
        Ok(match self {
            Self::Request(request) => (b'R', serde_json::to_vec(request)?),
            Self::Input(bytes) => (b'I', bytes.clone()),
            Self::InputEnd => (b'Z', Vec::new()),
            Self::Started { pid } => (b'S', serde_json::to_vec(&StartedBody { pid: *pid })?),
            Self::Output(bytes) => (b'O', bytes.clone()),
            Self::Error(bytes) => (b'E', bytes.clone()),
            Self::Exit(report) => (b'X', serde_json::to_vec(report)?),
            Self::OutputEnd => (b'D', Vec::new()),
            Self::Open(request) => (b'P', serde_json::to_vec(request)?),
            Self::Opened(report) => (b'Q', serde_json::to_vec(report)?),
            Self::PrepareWrite(request) => (b'W', serde_json::to_vec(request)?),
            Self::WritePrepared(report) => (b'w', serde_json::to_vec(report)?),
            Self::WriteAll => (b'A', Vec::new()),
            Self::ReadExisting => (b'G', Vec::new()),
            Self::ExistingEnd => (b'g', Vec::new()),
            Self::ReplaceAll => (b'L', Vec::new()),
            Self::Written { created } => (
                b'K',
                serde_json::to_vec(&WrittenBody { created: *created })?,
            ),
            Self::Refused(message) => (
                b'F',
                serde_json::to_vec(&RefusedBody {
                    message: message.clone(),
                })?,
            ),
        })
    }

    /// The frame as it goes on the wire.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let (tag, body) = self.parts()?;
        if body.len() > MAX_FRAME_BYTES {
            bail!("a frame of {} bytes is over the limit", body.len());
        }
        let mut frame = Vec::with_capacity(body.len() + 5);
        frame.push(tag);
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        Ok(frame)
    }

    pub fn write(&self, mut writer: impl Write) -> Result<()> {
        writer.write_all(&self.encode()?)?;
        writer.flush()?;
        Ok(())
    }

    /// The next frame, or `None` when the peer closed the connection
    /// between frames.
    pub fn read(mut reader: impl Read) -> Result<Option<Self>> {
        let mut head = [0_u8; 5];
        match reader.read(&mut head[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                return Self::read(reader);
            }
            Err(error) => return Err(error.into()),
        }
        reader
            .read_exact(&mut head[1..])
            .context("the connection closed inside a frame")?;
        let length = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        if length > MAX_FRAME_BYTES {
            bail!("a frame of {length} bytes is over the limit");
        }
        let mut body = vec![0_u8; length];
        reader
            .read_exact(&mut body)
            .context("the connection closed inside a frame")?;
        Ok(Some(match head[0] {
            b'R' => Self::Request(serde_json::from_slice(&body).context("invalid request")?),
            b'I' => Self::Input(body),
            b'Z' => Self::InputEnd,
            b'S' => {
                let started: StartedBody = serde_json::from_slice(&body)?;
                Self::Started { pid: started.pid }
            }
            b'O' => Self::Output(body),
            b'E' => Self::Error(body),
            b'X' => Self::Exit(serde_json::from_slice(&body)?),
            b'D' => Self::OutputEnd,
            b'P' => Self::Open(serde_json::from_slice(&body).context("invalid open request")?),
            b'Q' => Self::Opened(serde_json::from_slice(&body)?),
            b'W' => {
                Self::PrepareWrite(serde_json::from_slice(&body).context("invalid write request")?)
            }
            b'w' => Self::WritePrepared(serde_json::from_slice(&body)?),
            b'A' => Self::WriteAll,
            b'G' => Self::ReadExisting,
            b'g' => Self::ExistingEnd,
            b'L' => Self::ReplaceAll,
            b'K' => {
                let written: WrittenBody = serde_json::from_slice(&body)?;
                Self::Written {
                    created: written.created,
                }
            }
            b'F' => {
                let refused: RefusedBody = serde_json::from_slice(&body)?;
                Self::Refused(refused.message)
            }
            other => bail!("unknown frame {other:#04x}"),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request {
            version: PROTOCOL_VERSION,
            shell: Some("/bin/sh".into()),
            command: "true".into(),
            cwd: "/".into(),
            env: vec![("TERM".into(), "dumb".into())],
            call_id: Some("call_1".into()),
        }
    }

    #[test]
    fn frames_survive_a_round_trip() {
        let frames = [
            Frame::Request(request()),
            Frame::Input(b"in".to_vec()),
            Frame::InputEnd,
            Frame::Started { pid: 7 },
            Frame::Output(b"out".to_vec()),
            Frame::Error(Vec::new()),
            Frame::Exit(ExitReport {
                code: Some(3),
                signal: None,
                lingering: true,
            }),
            Frame::OutputEnd,
            Frame::Open(OpenRequest {
                version: PROTOCOL_VERSION,
                root: "/work".into(),
                path: "notes/a.txt".into(),
                kind: xshell_execution::ObjectKind::File,
            }),
            Frame::Opened(OpenedReport {
                path: "/work/notes/a.txt".into(),
                identities: vec![(1, 2), (1, u64::MAX)],
            }),
            Frame::PrepareWrite(WriteRequest {
                version: PROTOCOL_VERSION,
                root: "/work".into(),
                path: "notes/a.txt".into(),
                must_exist: false,
            }),
            Frame::WritePrepared(xshell_execution::WriteReport {
                path: "/work/notes/a.txt".into(),
                exists: true,
                must_exist: false,
                identities: vec![(1, 2)],
            }),
            Frame::WriteAll,
            Frame::ReadExisting,
            Frame::ExistingEnd,
            Frame::ReplaceAll,
            Frame::Written { created: true },
            Frame::Refused("no".into()),
        ];
        let mut wire = Vec::new();
        for frame in &frames {
            frame.write(&mut wire).unwrap();
        }
        let mut reader = wire.as_slice();
        for frame in &frames {
            assert_eq!(Frame::read(&mut reader).unwrap().as_ref(), Some(frame));
        }
        assert_eq!(Frame::read(&mut reader).unwrap(), None);
    }

    #[test]
    fn oversized_truncated_and_unknown_frames_are_errors() {
        let mut oversized = vec![b'O'];
        oversized.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_be_bytes());
        assert!(Frame::read(oversized.as_slice()).is_err());
        assert!(Frame::read([b'O', 0, 0, 0, 4, 1].as_slice()).is_err());
        assert!(Frame::read([b'?', 0, 0, 0, 0].as_slice()).is_err());
        // A request with a field this build does not know is refused, not
        // run without it.
        let body = br#"{"version":4,"shell":"/bin/sh","command":"true","cwd":"/","uid":0}"#;
        let mut frame = vec![b'R'];
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(body);
        assert!(Frame::read(frame.as_slice()).is_err());
    }

    #[test]
    fn only_listed_variables_may_be_set() {
        for name in [
            "TERM",
            "LANG",
            "LC_ALL",
            "COLUMNS",
            "XSHELL_SESSION",
            "NO_COLOR",
        ] {
            assert!(permitted_variable(name), "{name}");
        }
        for name in [
            "PATH",
            "HOME",
            "LD_PRELOAD",
            "SHELL",
            "BASH_ENV",
            "lc_all",
            "",
        ] {
            assert!(!permitted_variable(name), "{name}");
        }
    }

    #[test]
    fn a_signal_reads_as_a_shell_status() {
        let killed = ExitReport {
            code: None,
            signal: Some(9),
            lingering: false,
        };
        assert_eq!(killed.status(), 137);
        let exited = ExitReport {
            code: Some(2),
            signal: None,
            lingering: false,
        };
        assert_eq!(exited.status(), 2);
    }
}
