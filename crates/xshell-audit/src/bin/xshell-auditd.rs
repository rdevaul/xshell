use anyhow::{Context, Result, bail};
use clap::Parser;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use xshell_audit::{
    AUDIT_PROTOCOL_VERSION, AuditConfig, AuditLogWriter, ClientRequest, ServerResponse,
    SigningIdentity,
};

const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

/// How long a reply may take to be written. A peer that stops reading must
/// not hold a thread.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the accept loop waits after a failed accept, so that running out
/// of descriptors does not turn into a busy loop.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug, Parser)]
#[command(version, about = "Privileged append-only audit service for xshell")]
struct Args {
    #[arg(long)]
    config: Option<PathBuf>,

    #[arg(long)]
    directory: Option<PathBuf>,

    #[arg(long)]
    socket: Option<PathBuf>,

    #[arg(long)]
    checkpoint_interval: Option<u64>,

    #[arg(
        long,
        help = "Check a running service by opening and closing an audit log"
    )]
    probe: bool,

    #[arg(
        long,
        default_value_t = 512,
        help = "Connections served at once, across all users"
    )]
    max_connections: usize,

    #[arg(
        long,
        default_value_t = 320,
        help = "Connections served at once for one user (xshelld holds one per session it hosts)"
    )]
    max_connections_per_user: usize,

    #[arg(
        long,
        default_value_t = 10_000,
        value_name = "MILLISECONDS",
        help = "How long a new connection has to send its open request"
    )]
    open_timeout_ms: u64,

    #[arg(
        long = "allow-uid",
        value_name = "UID",
        help = "Serve only this user ID (repeatable). Without it, any user the socket admits is served"
    )]
    allowed_uids: Vec<u32>,
}

/// Who may connect and how many connections are served at once (F36).
///
/// Each connection has a thread, and each open session a file, so without a
/// bound any user the socket admits could exhaust the service for everyone.
/// The per-user bound keeps one user from taking every place.
struct Admission {
    /// How long a new connection has to send its open request. An open
    /// session has no such limit: a quiet one is normal.
    open_timeout: Duration,
    max_connections: usize,
    max_per_user: usize,
    allowed_uids: Vec<u32>,
    served: Mutex<HashMap<u32, usize>>,
}

/// One served connection's place, given back when it is dropped.
struct Place {
    admission: Arc<Admission>,
    uid: u32,
}

impl Admission {
    fn admit(self: &Arc<Self>, uid: u32) -> Result<Place, String> {
        if !self.allowed_uids.is_empty() && !self.allowed_uids.contains(&uid) {
            return Err(format!("user {uid} may not use this audit service"));
        }
        let mut served = self.served.lock().unwrap_or_else(|lock| lock.into_inner());
        if served.values().sum::<usize>() >= self.max_connections {
            return Err("the audit service is serving its limit of connections".into());
        }
        let mine = served.entry(uid).or_insert(0);
        if *mine >= self.max_per_user {
            return Err(format!(
                "the audit service is serving its limit of connections for user {uid}"
            ));
        }
        *mine += 1;
        Ok(Place {
            admission: Arc::clone(self),
            uid,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut served = self
            .admission
            .served
            .lock()
            .unwrap_or_else(|lock| lock.into_inner());
        if let Some(count) = served.get_mut(&self.uid) {
            *count -= 1;
            if *count == 0 {
                served.remove(&self.uid);
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    audit: AuditConfig,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let config = load_config(args.config.as_deref())?;
    let socket = args
        .socket
        .or(config.socket)
        .context("audit socket is required (--socket or audit.socket)")?;
    if args.probe {
        return xshell_audit::AuditClient::probe(&socket, env!("CARGO_PKG_VERSION"));
    }
    let directory = args
        .directory
        .or(config.directory)
        .context("audit directory is required (--directory or audit.directory)")?;
    let checkpoint_interval = args
        .checkpoint_interval
        .unwrap_or(config.checkpoint_interval);

    let identity = SigningIdentity::load_or_create(&directory)?;
    prepare_socket(&socket)?;
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("cannot bind audit socket {}", socket.display()))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o660))?;
    println!("xshell-auditd listening on {}", socket.display());
    println!("audit directory: {}", directory.display());
    println!("signing key ID: {}", identity.key_id());

    let admission = Arc::new(Admission {
        open_timeout: Duration::from_millis(args.open_timeout_ms.max(1)),
        max_connections: args.max_connections.max(1),
        max_per_user: args.max_connections_per_user.max(1),
        allowed_uids: args.allowed_uids,
        served: Mutex::new(HashMap::new()),
    });
    for connection in listener.incoming() {
        match connection {
            Ok(stream) => serve(
                stream,
                &admission,
                &directory,
                &identity,
                checkpoint_interval,
            ),
            Err(error) => {
                eprintln!("xshell-auditd accept error: {error}");
                thread::sleep(ACCEPT_RETRY_DELAY);
            }
        }
    }
    Ok(())
}

/// Admit `stream` and hand it to a thread, or refuse it. Nothing here waits
/// on the peer for longer than a write deadline, so one connection cannot
/// hold up the accept loop.
fn serve(
    mut stream: UnixStream,
    admission: &Arc<Admission>,
    directory: &Path,
    identity: &SigningIdentity,
    checkpoint_interval: u64,
) {
    if let Err(error) = stream.set_write_timeout(Some(WRITE_TIMEOUT)) {
        eprintln!("xshell-auditd: cannot configure a connection: {error}");
        return;
    }
    let client_uid = match xshell_platform::peer_uid(&stream) {
        Ok(uid) => uid,
        Err(error) => {
            eprintln!("xshell-auditd: cannot identify a client: {error:#}");
            return;
        }
    };
    let place = match admission.admit(client_uid) {
        Ok(place) => place,
        Err(refusal) => {
            let _ = send_error(&mut stream, &refusal);
            return;
        }
    };
    let directory = directory.to_owned();
    let identity = identity.clone();
    let open_timeout = admission.open_timeout;
    // A thread that cannot be started (the process is out of threads or
    // memory) drops the connection; it must not take the service down.
    let spawned = thread::Builder::new()
        .name("xshell-auditd-client".into())
        .spawn(move || {
            let _place = place;
            if let Err(error) = handle_client(
                stream,
                client_uid,
                open_timeout,
                &directory,
                identity,
                checkpoint_interval,
            ) {
                eprintln!("xshell-auditd client error: {error:#}");
            }
        });
    if let Err(error) = spawned {
        eprintln!("xshell-auditd: cannot serve a connection: {error}");
    }
}

fn load_config(path: Option<&Path>) -> Result<AuditConfig> {
    let Some(path) = path else {
        return Ok(AuditConfig::default());
    };
    let source = fs::read_to_string(path)
        .with_context(|| format!("cannot read configuration file {}", path.display()))?;
    let config: ConfigFile = toml::from_str(&source)
        .with_context(|| format!("invalid configuration file {}", path.display()))?;
    Ok(config.audit)
}

fn prepare_socket(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .context("audit socket must have a parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("cannot create socket directory {}", parent.display()))?;
    if path.exists() {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.file_type().is_socket() {
            bail!("refusing to replace non-socket path {}", path.display());
        }
        fs::remove_file(path)
            .with_context(|| format!("cannot remove stale audit socket {}", path.display()))?;
    }
    Ok(())
}

fn handle_client(
    stream: UnixStream,
    client_uid: u32,
    open_timeout: Duration,
    directory: &Path,
    identity: SigningIdentity,
    checkpoint_interval: u64,
) -> Result<()> {
    // A connection that never opens a session is dropped. The deadline is
    // for the whole request, so it cannot be stretched a byte at a time.
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    let opened_by = std::time::Instant::now() + open_timeout;
    let Some(mut line) = read_request_line(&mut reader, Some(opened_by))
        .context("no open request arrived in time")?
    else {
        return Ok(());
    };
    let request: ClientRequest = serde_json::from_str(&line).context("invalid open request")?;
    let ClientRequest::Open {
        protocol_version,
        client_version: _,
    } = request
    else {
        send_error(&mut writer, "first request must open a session")?;
        return Ok(());
    };
    if protocol_version != AUDIT_PROTOCOL_VERSION {
        send_error(
            &mut writer,
            &format!(
                "client speaks audit protocol {protocol_version} but this xshell-auditd requires \
                 {AUDIT_PROTOCOL_VERSION}; upgrade the client or restart xshell-auditd from the \
                 same build"
            ),
        )?;
        return Ok(());
    }

    // An open session may be quiet for as long as it likes.
    writer.set_read_timeout(None)?;
    let mut log = AuditLogWriter::create(directory, identity, client_uid, checkpoint_interval)?;
    send(
        &mut writer,
        &ServerResponse::Opened {
            protocol_version: AUDIT_PROTOCOL_VERSION,
            session_id: log.session_id().to_owned(),
            signing_key_id: log.signing_key_id().to_owned(),
        },
    )?;

    loop {
        let Some(next_line) = read_request_line(&mut reader, None)? else {
            return Ok(());
        };
        line = next_line;
        let request: ClientRequest = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(_) => {
                send_error(&mut writer, "invalid audit request")?;
                return Ok(());
            }
        };
        match request {
            ClientRequest::Append { event } => match log.append(event) {
                Ok(record) => send(
                    &mut writer,
                    &ServerResponse::Ack {
                        sequence: record.body.sequence,
                        record_hash: record.record_hash,
                    },
                )?,
                Err(error) => {
                    send_error(&mut writer, &format!("durable append failed: {error}"))?;
                    return Err(error);
                }
            },
            ClientRequest::Close => {
                let checkpoint = log.close()?;
                send(&mut writer, &ServerResponse::Closed { checkpoint })?;
                return Ok(());
            }
            ClientRequest::Open { .. } => {
                send_error(&mut writer, "session is already open")?;
                return Ok(());
            }
        }
    }
}

/// Read one request line. With a `deadline`, the whole line must arrive by
/// it: the socket's read timeout bounds each read, and this bounds their sum.
fn read_request_line(
    reader: &mut BufReader<UnixStream>,
    deadline: Option<std::time::Instant>,
) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    let Some(deadline) = deadline else {
        reader
            .by_ref()
            .take((MAX_REQUEST_BYTES + 1) as u64)
            .read_until(b'\n', &mut bytes)?;
        return finish_request_line(bytes);
    };
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            bail!("timed out");
        }
        reader.get_ref().set_read_timeout(Some(remaining))?;
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let end = available.iter().position(|byte| *byte == b'\n');
        let taken = end.map_or(available.len(), |end| end + 1);
        bytes.extend_from_slice(&available[..taken]);
        reader.consume(taken);
        if end.is_some() || bytes.len() > MAX_REQUEST_BYTES {
            break;
        }
    }
    finish_request_line(bytes)
}

fn finish_request_line(bytes: Vec<u8>) -> Result<Option<String>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() > MAX_REQUEST_BYTES || bytes.last() != Some(&b'\n') {
        bail!("audit request exceeds {MAX_REQUEST_BYTES} bytes");
    }
    String::from_utf8(bytes)
        .map(Some)
        .context("audit request is not valid UTF-8")
}

fn send(stream: &mut UnixStream, response: &ServerResponse) -> Result<()> {
    serde_json::to_writer(&mut *stream, response)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}

fn send_error(stream: &mut UnixStream, message: &str) -> Result<()> {
    send(
        stream,
        &ServerResponse::Error {
            message: message.into(),
        },
    )
}
