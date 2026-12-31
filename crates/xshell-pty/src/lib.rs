use anyhow::{Context, Result, bail};
use nix::pty::Winsize;
use nix::sys::termios::{FlushArg, SetArg, Termios, cfmakeraw, tcflush, tcgetattr, tcsetattr};
use std::env;
use std::ffi::CStr;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const RELAY_BUFFER_BYTES: usize = 16 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const REMOTE_INPUT_BYTES: usize = 16 * 1024;
const REMOTE_WAIT: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtySize {
    pub rows: u16,
    pub columns: u16,
}

impl Default for PtySize {
    fn default() -> Self {
        Self {
            rows: 24,
            columns: 80,
        }
    }
}

pub fn parse_escape_prefix(value: &str) -> Result<u8> {
    let value = value.trim().to_ascii_lowercase();
    if let Some(key) = value.strip_prefix("ctrl-") {
        let bytes = key.as_bytes();
        if bytes.len() == 1 && (b'@'..=b'_').contains(&bytes[0].to_ascii_uppercase()) {
            return Ok(bytes[0].to_ascii_uppercase() & 0x1f);
        }
    }
    let bytes = value.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_graphic() {
        return Ok(bytes[0]);
    }
    bail!("PTY escape must be a single ASCII key or ctrl-KEY (for example ctrl-])")
}

/// Name the terminal function an escape prefix takes over, if any.
///
/// The prefix is consumed before anything else sees it: `route_escape_input`
/// intercepts the raw byte ahead of an attached full-screen program, and the
/// session prompt binds the same key ahead of the line editor. Choosing one of
/// these bytes is allowed — a user may well be driving an editor that does not
/// privilege them — but that key stops doing its usual job everywhere in
/// xshell, so the caller should say so rather than let it fail silently.
///
/// Returns `None` for prefixes that shadow nothing, such as the `ctrl-]`
/// default.
#[must_use]
pub fn shadowed_terminal_key(escape_prefix: u8) -> Option<&'static str> {
    match escape_prefix {
        0x03 => Some("Ctrl-C (interrupt)"),
        0x04 => Some("Ctrl-D (end of input)"),
        0x08 => Some("Backspace"),
        0x09 => Some("Tab (completion)"),
        0x0d => Some("Enter (submit)"),
        0x1b => Some("Esc"),
        _ => None,
    }
}

impl From<PtySize> for Winsize {
    fn from(size: PtySize) -> Self {
        Self {
            ws_row: size.rows,
            ws_col: size.columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

impl From<Winsize> for PtySize {
    fn from(size: Winsize) -> Self {
        Self {
            rows: size.ws_row,
            columns: size.ws_col,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePtyChunk {
    pub output: Vec<u8>,
    pub input_accepted: usize,
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplexPtyEvent {
    Output(Vec<u8>),
    Exit(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplexPtyCommand {
    Input(Vec<u8>),
    Resize(PtySize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplexPtyOutcome {
    Exited(String),
    Detached,
    Last,
    Next,
    Previous,
    Switcher,
    Terminate,
}

/// An out-of-band command recognized by the interactive controller. These
/// commands are shared by PTY relays and structured agent-turn followers so
/// the configured prefix remains available regardless of what has focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerAction {
    Detach,
    Last,
    Next,
    Previous,
    Switcher,
    Terminate,
    Help,
}

/// Decode the command byte that follows the configured controller prefix.
pub fn controller_action_for_key(byte: u8) -> Option<ControllerAction> {
    match byte.to_ascii_lowercase() {
        b'd' => Some(ControllerAction::Detach),
        b'l' => Some(ControllerAction::Last),
        b'n' => Some(ControllerAction::Next),
        b'p' => Some(ControllerAction::Previous),
        b's' => Some(ControllerAction::Switcher),
        b'q' => Some(ControllerAction::Terminate),
        b'?' => Some(ControllerAction::Help),
        _ => None,
    }
}

/// Raw terminal input used while structured output (rather than a PTY) has
/// focus. Output processing remains enabled so ordinary line feeds emitted by
/// renderers still return the cursor to the first column. Ordinary input bytes
/// are returned to the caller; xshell currently ignores them because an agent
/// stream has no byte-oriented input sink.
pub struct ControllerInput {
    descriptor: RawFd,
    guard: TerminalGuard,
    escape_prefix: u8,
    prefix_pending: bool,
}

impl ControllerInput {
    /// Enter raw input mode while preserving the controller's output flags.
    /// Non-interactive callers do not acquire input ownership and receive
    /// `None`.
    pub fn acquire(escape_prefix: u8) -> Result<Option<Self>> {
        if !controller_is_terminal() {
            return Ok(None);
        }
        let terminal = io::stdin();
        let descriptor = terminal.as_raw_fd();
        let original = tcgetattr(terminal.as_fd()).context("cannot read terminal attributes")?;
        let guard = TerminalGuard::enter_input_raw(descriptor, original)?;
        Ok(Some(Self {
            descriptor,
            guard,
            escape_prefix,
            prefix_pending: false,
        }))
    }

    /// Wait for controller input and split it into ordinary bytes and at most
    /// one recognized out-of-band action.
    pub fn read(&mut self, wait: Duration) -> Result<(Vec<u8>, Option<ControllerAction>)> {
        let timeout = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
        let mut descriptor = libc::pollfd {
            fd: self.descriptor,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `descriptor` is one initialized `pollfd`, matching the count of 1.
        let result = unsafe { libc::poll(&mut descriptor, 1, timeout) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok((Vec::new(), None));
            }
            return Err(error).context("cannot poll controller input");
        }
        if result == 0 || descriptor.revents & libc::POLLIN == 0 {
            return Ok((Vec::new(), None));
        }
        let mut input = [0_u8; REMOTE_INPUT_BYTES];
        // SAFETY: `input` is writable for the `input.len()` bytes passed; read(2) writes at
        // most that many. A stale descriptor fails rather than touching memory.
        let count =
            unsafe { libc::read(self.descriptor, input.as_mut_ptr().cast(), input.len() as _) };
        if count < 0 {
            let error = io::Error::last_os_error();
            if matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) {
                return Ok((Vec::new(), None));
            }
            return Err(error).context("cannot read controller input");
        }
        if count == 0 {
            return Ok((Vec::new(), None));
        }
        Ok(route_escape_input(
            &input[..count as usize],
            self.escape_prefix,
            &mut self.prefix_pending,
        ))
    }

    /// Drop every byte the terminal has received but xshell has not read,
    /// including a half-typed escape sequence. Called before and just after an
    /// approval prompt so keys typed while the agent was working cannot answer
    /// it (F20).
    pub fn discard_pending(&mut self) -> Result<()> {
        self.prefix_pending = false;
        discard_terminal_input(self.descriptor)
    }

    /// Restore cooked input before displaying a picker or line editor.
    pub fn restore(&mut self) -> Result<()> {
        self.guard.restore()
    }
}

/// Discard input queued on a terminal that nothing has read yet
/// (`tcflush(TCIFLUSH)`), in raw or canonical mode. A partial canonical line is
/// dropped too, although its echo stays on the screen.
pub fn discard_terminal_input(descriptor: RawFd) -> Result<()> {
    // SAFETY: callers pass a descriptor they hold open (the process's stdin or
    // a controller's terminal) for the duration of this call.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(descriptor) };
    tcflush(borrowed, FlushArg::TCIFLUSH).context("cannot discard pending terminal input")
}

/// An exchange-driven PTY process. The caller supplies bounded input and drains
/// bounded output through `exchange`; dropping it terminates the child.
pub struct RemotePtyProcess {
    master: OwnedFd,
    child: Child,
    /// Set when the command has been reaped: by `exchange`, with its exit
    /// status, or by `terminate`.
    exit_status: Option<String>,
    master_closed: bool,
}

impl RemotePtyProcess {
    pub fn spawn(
        command: &str,
        cwd: &Path,
        size: PtySize,
        terminal_type: Option<&str>,
    ) -> Result<Self> {
        if command.trim().is_empty() {
            bail!("PTY command is empty");
        }
        let (master, mut child) = spawn_child(command, cwd, None, size.into(), terminal_type)?;
        if let Err(error) = set_nonblocking(master.as_raw_fd()) {
            terminate(&mut child, &master);
            return Err(error);
        }
        Ok(Self {
            master,
            child,
            exit_status: None,
            master_closed: false,
        })
    }

    pub fn exchange(
        &mut self,
        input: &[u8],
        size: PtySize,
        wait: Duration,
        output_limit: usize,
    ) -> Result<RemotePtyChunk> {
        if output_limit == 0 {
            bail!("PTY output limit must be positive");
        }
        set_pty_size(self.master.as_raw_fd(), size.into())?;
        let input_accepted = write_available(self.master.as_raw_fd(), input)?;
        let mut output = vec![0_u8; output_limit];
        let count = read_available(
            self.master.as_raw_fd(),
            &mut output,
            wait,
            &mut self.master_closed,
        )?;
        output.truncate(count);
        // The command is reaped only once its terminal has closed. Until
        // then it stays unreaped even after it exits, which keeps its
        // process id, and so the id of the group it leads, from being given
        // to another process. `terminate` kills that group by id; were the
        // command reaped here first, the kill could reach an unrelated
        // group that had since been given the id (F26).
        if self.master_closed
            && self.exit_status.is_none()
            && let Some(status) = self
                .child
                .try_wait()
                .context("cannot inspect PTY command")?
        {
            self.exit_status = Some(status.to_string());
        }
        let status = self
            .master_closed
            .then(|| self.exit_status.clone())
            .flatten();
        Ok(RemotePtyChunk {
            output,
            input_accepted,
            status,
        })
    }

    /// Ask the application currently in the foreground of the pseudoterminal
    /// to repaint itself. Reapplying an unchanged window size is not required
    /// to generate `SIGWINCH`, so attachments request it explicitly.
    pub fn request_redraw(&self) -> Result<()> {
        // SAFETY: tcgetpgrp(3) only reads a property of `self.master`, an open descriptor
        // `self` owns.
        let process_group = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        if process_group < 0 {
            return Err(io::Error::last_os_error())
                .context("cannot find the foreground PTY process group");
        }
        if process_group <= 1 {
            bail!("invalid foreground PTY process group {process_group}");
        }
        // SAFETY: kill(2) has no memory-safety preconditions; `process_group > 1` was checked
        // above, so this cannot signal init or every process.
        if unsafe { libc::kill(-process_group, libc::SIGWINCH) } < 0 {
            return Err(io::Error::last_os_error()).context("cannot request a PTY redraw");
        }
        Ok(())
    }

    pub fn terminate(&mut self) {
        self.master_closed = true;
        // A status means the command was reaped, by `exchange` or by an
        // earlier call. Its process id may belong to another process by
        // now, so nothing is signalled (F26).
        if self.exit_status.is_some() {
            return;
        }
        terminate(&mut self.child, &self.master);
        self.exit_status = Some("terminated".into());
    }
}

impl Drop for RemotePtyProcess {
    fn drop(&mut self) {
        if !self.master_closed || self.exit_status.is_none() {
            self.terminate();
        }
    }
}

/// Relay the controller terminal through a request/response transport. The
/// callback must return the number of leading input bytes accepted by the
/// remote PTY, any output bytes, and the final status when the PTY closes.
pub fn relay_remote(
    mut exchange: impl FnMut(&[u8], PtySize, Duration) -> Result<RemotePtyChunk>,
) -> Result<String> {
    if !controller_is_terminal() {
        bail!("remote PTY execution requires terminal stdin and stdout");
    }
    let terminal = io::stdin();
    let terminal_fd = terminal.as_raw_fd();
    let original = tcgetattr(terminal.as_fd()).context("cannot read terminal attributes")?;
    let mut guard = TerminalGuard::enter(terminal_fd, original)?;
    let result = relay_remote_inner(terminal_fd, io::stdout(), &mut exchange);
    guard.restore()?;
    result
}

/// Relay a framed, full-duplex PTY transport while keeping the controller
/// terminal in raw mode. `transport_fd` must become readable whenever
/// `receive` can consume one complete event.
pub fn relay_duplex(
    transport_fd: RawFd,
    escape_prefix: u8,
    send: impl FnMut(DuplexPtyCommand) -> Result<()>,
    receive: impl FnMut() -> Result<DuplexPtyEvent>,
) -> Result<DuplexPtyOutcome> {
    relay_duplex_inset(transport_fd, escape_prefix, Inset::default(), send, receive)
}

/// As [`relay_duplex`], with the program's output set in by `inset` outside
/// the alternate screen, as [`run_inset`] does for a local command: the
/// remote PTY is told the terminal is that much narrower.
pub fn relay_duplex_inset(
    transport_fd: RawFd,
    escape_prefix: u8,
    inset: Inset,
    mut send: impl FnMut(DuplexPtyCommand) -> Result<()>,
    mut receive: impl FnMut() -> Result<DuplexPtyEvent>,
) -> Result<DuplexPtyOutcome> {
    if !controller_is_terminal() {
        bail!("duplex PTY execution requires terminal stdin and stdout");
    }
    let terminal = io::stdin();
    let terminal_fd = terminal.as_raw_fd();
    let original = tcgetattr(terminal.as_fd()).context("cannot read terminal attributes")?;
    let mut guard = TerminalGuard::enter(terminal_fd, original)?;
    let result = relay_duplex_inner(
        terminal_fd,
        transport_fd,
        escape_prefix,
        inset,
        io::stdout(),
        &mut send,
        &mut receive,
    );
    guard.restore()?;
    result
}

#[allow(clippy::too_many_arguments)]
fn relay_duplex_inner(
    terminal_fd: RawFd,
    transport_fd: RawFd,
    escape_prefix: u8,
    inset: Inset,
    output: impl Write,
    send: &mut impl FnMut(DuplexPtyCommand) -> Result<()>,
    receive: &mut impl FnMut() -> Result<DuplexPtyEvent>,
) -> Result<DuplexPtyOutcome> {
    let mut output = InsetOutput::new(output, inset.left);
    // The size the remote program is told: narrower by the inset, except on
    // the alternate screen, which is the program's own.
    let told = |size: PtySize, alternate: bool| {
        if alternate {
            size
        } else {
            let taken = inset.left.saturating_add(inset.right);
            PtySize {
                columns: size.columns.saturating_sub(taken).max(20.min(size.columns)),
                ..size
            }
        }
    };
    let mut size = terminal_size(terminal_fd)
        .map(PtySize::from)
        .unwrap_or_default();
    let mut size_sent = false;
    let mut input = vec![0_u8; REMOTE_INPUT_BYTES];
    let mut terminal_open = true;
    let mut prefix_pending = false;
    loop {
        let mut descriptors = [
            libc::pollfd {
                fd: terminal_fd,
                events: if terminal_open { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: transport_fd,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
        ];
        let timeout = if size_sent {
            i32::try_from(POLL_INTERVAL.as_millis()).unwrap_or(100)
        } else {
            0
        };
        // SAFETY: `descriptors` is an initialized array whose length is the count passed.
        let polled = unsafe { libc::poll(descriptors.as_mut_ptr(), 2, timeout) };
        if polled < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error).context("duplex PTY poll failed");
            }
        }

        // Read a queued exit before sending the initial resize. A completed job
        // can close its write side between attachment and entering this relay;
        // treating the resize write as authoritative would surface EPIPE and
        // discard the valid exit frame already waiting in the read buffer.
        if descriptors[1].revents & libc::POLLIN != 0 {
            match receive()? {
                DuplexPtyEvent::Output(bytes) => {
                    // Into or out of the alternate screen: the program's
                    // width changes with it.
                    if output.feed(&bytes)?
                        && size_sent
                        && !send_duplex_command(
                            send,
                            DuplexPtyCommand::Resize(told(size, output.alternate)),
                        )?
                    {
                        continue;
                    }
                }
                DuplexPtyEvent::Exit(status) => return Ok(DuplexPtyOutcome::Exited(status)),
                DuplexPtyEvent::Error(message) => bail!("remote PTY failed: {message}"),
            }
        } else if descriptors[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            bail!("duplex PTY transport closed before reporting status");
        }

        if !size_sent {
            if !send_duplex_command(send, DuplexPtyCommand::Resize(told(size, output.alternate)))? {
                continue;
            }
            size_sent = true;
        }

        if descriptors[0].revents & libc::POLLIN != 0 {
            // SAFETY: `input` is writable for the `input.len()` bytes passed; read(2) writes at
            // most that many. A stale descriptor fails rather than touching memory.
            let count =
                unsafe { libc::read(terminal_fd, input.as_mut_ptr().cast(), input.len() as _) };
            if count > 0 {
                let (bytes, action) = route_escape_input(
                    &input[..count as usize],
                    escape_prefix,
                    &mut prefix_pending,
                );
                if !bytes.is_empty() && !send_duplex_command(send, DuplexPtyCommand::Input(bytes))?
                {
                    continue;
                }
                if let Some(action) = action {
                    if action == ControllerAction::Help {
                        output.feed(
                            b"\r\n[xshell: d detach | s switch | l last | n/p next/previous | q terminate | ? help]\r\n",
                        )?;
                        if !send_duplex_command(
                            send,
                            DuplexPtyCommand::Resize(told(size, output.alternate)),
                        )? {
                            continue;
                        }
                    } else {
                        return Ok(action.into());
                    }
                }
            } else if count == 0 {
                terminal_open = false;
            } else {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted
                    && error.kind() != io::ErrorKind::WouldBlock
                {
                    return Err(error).context("cannot read controller terminal");
                }
            }
        }

        let updated = terminal_size(terminal_fd)
            .map(PtySize::from)
            .unwrap_or(size);
        if updated != size {
            if !send_duplex_command(
                send,
                DuplexPtyCommand::Resize(told(updated, output.alternate)),
            )? {
                continue;
            }
            size = updated;
        }
    }
}

fn send_duplex_command(
    send: &mut impl FnMut(DuplexPtyCommand) -> Result<()>,
    command: DuplexPtyCommand,
) -> Result<bool> {
    match send(command) {
        Ok(()) => Ok(true),
        Err(error) if is_closed_transport(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

fn is_closed_transport(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotConnected
            )
        })
    })
}

impl From<ControllerAction> for DuplexPtyOutcome {
    fn from(action: ControllerAction) -> Self {
        match action {
            ControllerAction::Detach => Self::Detached,
            ControllerAction::Last => Self::Last,
            ControllerAction::Next => Self::Next,
            ControllerAction::Previous => Self::Previous,
            ControllerAction::Switcher => Self::Switcher,
            ControllerAction::Terminate => Self::Terminate,
            ControllerAction::Help => unreachable!("help does not leave the PTY relay"),
        }
    }
}

fn route_escape_input(
    input: &[u8],
    prefix: u8,
    prefix_pending: &mut bool,
) -> (Vec<u8>, Option<ControllerAction>) {
    let mut forwarded = Vec::with_capacity(input.len() + 1);
    for &byte in input {
        if !*prefix_pending {
            if byte == prefix {
                *prefix_pending = true;
            } else {
                forwarded.push(byte);
            }
            continue;
        }
        *prefix_pending = false;
        if byte == prefix {
            forwarded.push(prefix);
            continue;
        }
        let action = controller_action_for_key(byte);
        if let Some(action) = action {
            return (forwarded, Some(action));
        }
        forwarded.extend_from_slice(&[prefix, byte]);
    }
    (forwarded, None)
}

fn relay_remote_inner(
    terminal_fd: RawFd,
    mut output: impl Write,
    exchange: &mut impl FnMut(&[u8], PtySize, Duration) -> Result<RemotePtyChunk>,
) -> Result<String> {
    let mut pending = Vec::new();
    loop {
        if pending.len() < REMOTE_INPUT_BYTES {
            let mut input = vec![0_u8; REMOTE_INPUT_BYTES - pending.len()];
            let count = read_terminal_available(terminal_fd, &mut input)?;
            pending.extend_from_slice(&input[..count]);
        }
        let size = terminal_size(terminal_fd)
            .map(PtySize::from)
            .unwrap_or_default();
        let chunk = exchange(&pending, size, REMOTE_WAIT)?;
        if chunk.input_accepted > pending.len() {
            bail!("remote PTY accepted an invalid input length");
        }
        pending.drain(..chunk.input_accepted);
        output.write_all(&chunk.output)?;
        output.flush()?;
        if let Some(status) = chunk.status {
            return Ok(status);
        }
    }
}

/// Whether an interactive PTY can be attached to the controller's terminal.
pub fn controller_is_terminal() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub fn controller_size() -> Option<PtySize> {
    controller_is_terminal()
        .then(|| terminal_size(io::stdin().as_raw_fd()).map(PtySize::from))
        .flatten()
}

/// Columns kept clear on each side of a command's output, for a controller
/// that draws a margin around its transcript. A program that switches to the
/// alternate screen (an editor, a pager, `top`) gets the whole terminal
/// until it switches back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Inset {
    pub left: u16,
    pub right: u16,
}

/// Run a user-entered shell command in a transient pseudoterminal and relay the
/// controller terminal byte-for-byte until the command exits.
pub fn run(command: &str, cwd: &Path) -> Result<ExitStatus> {
    run_inset(command, cwd, Inset::default())
}

/// As [`run`], with the command's output set in by `inset` outside the
/// alternate screen: it is told the terminal is that much narrower, and each
/// line, a carriage return included, starts `inset.left` columns in.
pub fn run_inset(command: &str, cwd: &Path, inset: Inset) -> Result<ExitStatus> {
    if command.trim().is_empty() {
        bail!("PTY command is empty");
    }
    if !controller_is_terminal() {
        bail!("PTY execution requires terminal stdin and stdout");
    }

    let terminal = io::stdin();
    let terminal_fd = terminal.as_raw_fd();
    let original = tcgetattr(terminal.as_fd()).context("cannot read terminal attributes")?;
    let initial_size = terminal_size(terminal_fd).unwrap_or(Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    });
    let (master, mut child) = spawn_child(
        command,
        cwd,
        Some(&original),
        inset.applied(initial_size),
        None,
    )?;
    let mut guard = match TerminalGuard::enter(terminal_fd, original) {
        Ok(guard) => guard,
        Err(error) => {
            terminate(&mut child, &master);
            return Err(error);
        }
    };
    let result = if inset == Inset::default() {
        relay(&master, child, terminal_fd, io::stdout(), initial_size)
    } else {
        relay_inset(&master, child, terminal_fd, inset, initial_size)
    };
    guard.restore()?;
    result
}

impl Inset {
    /// The size the command is told while its output is set in.
    fn applied(self, size: Winsize) -> Winsize {
        let taken = self.left.saturating_add(self.right);
        Winsize {
            ws_col: size.ws_col.saturating_sub(taken).max(20.min(size.ws_col)),
            ..size
        }
    }
}

static ALTERNATE: AtomicBool = AtomicBool::new(false);

/// Whether a command run with its output set in has the alternate screen
/// now: an editor, a pager.
pub fn alternate_screen() -> bool {
    ALTERNATE.load(Ordering::Relaxed)
}

/// Output set in by an [`Inset`] outside the alternate screen: the cursor
/// moves `left` columns in at the start and after every carriage return,
/// and escape sequences pass through whole. Tracks the alternate screen
/// (modes 47, 1047 and 1049), where output passes through untouched.
struct InsetOutput<W: Write> {
    inner: W,
    left: u16,
    alternate: bool,
    started: bool,
    /// The program's column on the current line, for tab stops: they count
    /// from the inset edge, not the terminal's.
    column: usize,
    /// An escape sequence not yet finished in the last write.
    pending: Vec<u8>,
}

impl<W: Write> InsetOutput<W> {
    fn new(inner: W, left: u16) -> Self {
        Self {
            inner,
            left,
            alternate: false,
            started: false,
            column: 0,
            pending: Vec::new(),
        }
    }

    fn indent(&self) -> Vec<u8> {
        format!("\x1b[{}C", self.left).into_bytes()
    }

    /// Write `bytes`, set in; returns whether the alternate screen changed.
    fn feed(&mut self, bytes: &[u8]) -> io::Result<bool> {
        // No inset: as it comes (a cursor move of 0 would still move one).
        if self.left == 0 {
            self.inner.write_all(bytes)?;
            self.inner.flush()?;
            return Ok(false);
        }
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(bytes);
        let was = self.alternate;
        let mut out = Vec::with_capacity(input.len() + 16);
        let mut index = 0;
        while index < input.len() {
            let byte = input[index];
            if byte == 0x1b {
                let rest = &input[index..];
                if rest.len() < 2 {
                    self.pending = rest.to_vec();
                    break;
                }
                if rest[1] == b'[' {
                    let Some(end) = rest[2..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
                        self.pending = rest.to_vec();
                        break;
                    };
                    let sequence = &rest[..2 + end + 1];
                    let mode = String::from_utf8_lossy(&sequence[2..sequence.len() - 1]);
                    let final_byte = sequence[sequence.len() - 1];
                    if (final_byte == b'h' || final_byte == b'l')
                        && ["?1049", "?1047", "?47"].contains(&mode.as_ref())
                    {
                        self.alternate = final_byte == b'h';
                    }
                    out.extend_from_slice(sequence);
                    index += sequence.len();
                    continue;
                }
                out.extend_from_slice(&rest[..2]);
                index += 2;
                continue;
            }
            if self.alternate {
                out.push(byte);
                index += 1;
                continue;
            }
            if !self.started && byte != b'\r' && byte != b'\n' {
                out.extend(self.indent());
                self.started = true;
            }
            match byte {
                b'\r' => {
                    out.push(byte);
                    out.extend(self.indent());
                    self.column = 0;
                }
                b'\t' => {
                    // Spaces to the program's next tab stop.
                    let next = (self.column / 8 + 1) * 8;
                    out.extend(std::iter::repeat_n(b' ', next - self.column));
                    self.column = next;
                }
                0x08 => {
                    out.push(byte);
                    self.column = self.column.saturating_sub(1);
                }
                // UTF-8 continuation bytes take no column of their own.
                0x80..=0xbf => out.push(byte),
                byte if byte >= 0x20 => {
                    out.push(byte);
                    self.column += 1;
                }
                _ => out.push(byte),
            }
            index += 1;
        }
        self.inner.write_all(&out)?;
        self.inner.flush()?;
        if was != self.alternate {
            ALTERNATE.store(self.alternate, Ordering::Relaxed);
        }
        Ok(was != self.alternate)
    }
}

impl<W: Write> Drop for InsetOutput<W> {
    /// The command is gone, whether or not it gave the screen back.
    fn drop(&mut self) {
        if self.alternate {
            ALTERNATE.store(false, Ordering::Relaxed);
        }
    }
}

fn relay_inset(
    master: &OwnedFd,
    mut child: Child,
    terminal_fd: RawFd,
    inset: Inset,
    size: Winsize,
) -> Result<ExitStatus> {
    if let Err(error) = relay_inset_bytes(master, terminal_fd, inset, size) {
        terminate(&mut child, master);
        return Err(error);
    }
    child.wait().context("cannot wait for PTY command")
}

fn relay_inset_bytes(
    master: &OwnedFd,
    terminal_fd: RawFd,
    inset: Inset,
    mut size: Winsize,
) -> Result<()> {
    let master_fd = master.as_raw_fd();
    let mut output = InsetOutput::new(io::stdout(), inset.left);
    let mut terminal_open = true;
    let mut master_open = true;
    let mut buffer = vec![0_u8; RELAY_BUFFER_BYTES];
    let told = |size: Winsize, alternate: bool| if alternate { size } else { inset.applied(size) };

    while master_open {
        if let Some(updated) = terminal_size(terminal_fd)
            && updated != size
        {
            size = updated;
            set_pty_size(master_fd, told(size, output.alternate))?;
        }

        let mut descriptors = [
            libc::pollfd {
                fd: terminal_fd,
                events: if terminal_open { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: master_fd,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
        ];
        let timeout = i32::try_from(POLL_INTERVAL.as_millis()).unwrap_or(100);
        // SAFETY: `descriptors` is an initialized array whose length is the count passed.
        let polled =
            unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, timeout) };
        if polled < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error).context("PTY relay poll failed");
            }
        }

        if descriptors[0].revents & libc::POLLIN != 0 {
            // SAFETY: `buffer` is writable for the `buffer.len()` bytes passed; read(2) writes
            // at most that many. A stale descriptor fails rather than touching memory.
            let count =
                unsafe { libc::read(terminal_fd, buffer.as_mut_ptr().cast(), buffer.len() as _) };
            if count > 0 {
                write_all_fd(master_fd, &buffer[..count as usize])?;
            } else if count == 0 {
                terminal_open = false;
            } else {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted
                    && error.kind() != io::ErrorKind::WouldBlock
                {
                    return Err(error).context("cannot read controller terminal");
                }
            }
        }

        if descriptors[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            // SAFETY: `buffer` is writable for the `buffer.len()` bytes passed; read(2) writes
            // at most that many. A stale descriptor fails rather than touching memory.
            let count =
                unsafe { libc::read(master_fd, buffer.as_mut_ptr().cast(), buffer.len() as _) };
            if count > 0 {
                // Entering or leaving the alternate screen changes the size
                // the program should see.
                if output.feed(&buffer[..count as usize])? {
                    set_pty_size(master_fd, told(size, output.alternate))?;
                }
            } else if count == 0 {
                master_open = false;
            } else {
                let error = io::Error::last_os_error();
                // Linux PTY masters report EIO after the last slave closes.
                if error.raw_os_error() == Some(libc::EIO) {
                    master_open = false;
                } else if error.kind() != io::ErrorKind::Interrupted
                    && error.kind() != io::ErrorKind::WouldBlock
                {
                    return Err(error).context("cannot read pseudoterminal");
                }
            }
        }
    }
    Ok(())
}

fn spawn_child(
    command: &str,
    cwd: &Path,
    terminal: Option<&Termios>,
    size: Winsize,
    terminal_type: Option<&str>,
) -> Result<(OwnedFd, Child)> {
    let (master, slave) = open_pty(size, terminal)?;
    let stdin = File::from(slave.try_clone().context("cannot clone PTY slave")?);
    let stdout = File::from(slave.try_clone().context("cannot clone PTY slave")?);
    let stderr = File::from(slave);
    let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let mut process = Command::new(&shell);
    process
        .arg("-lc")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    if let Some(terminal_type) = terminal_type {
        process.env("TERM", terminal_type);
    }
    // The user typed this command, so it keeps this process's environment,
    // except for provider credentials and xshell's own settings.
    for name in xshell_platform::environment::withheld_from_user_commands() {
        process.env_remove(name);
    }
    // Command performs its stdio duplication before this callback. Creating a
    // new session and claiming fd 0 makes the PTY slave the controlling
    // terminal, so its line discipline delivers terminal-generated signals
    // and SIGWINCH to
    // the foreground command rather than xshell.
    // SAFETY: The hook runs in the forked child before exec. It calls only setsid(2) and
    // ioctl(2), which are async-signal-safe, and neither allocates nor takes a lock.
    unsafe {
        process.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Keep every descriptor above 2 (other jobs' PTY masters, daemon
    // sockets) from crossing exec (finding F12).
    xshell_platform::descriptors::restrict_inherited_descriptors(&mut process);
    // The job is waited on here, so the daemon's orphan reaper leaves it
    // alone.
    let child =
        xshell_platform::children::spawn_waited(|| process.spawn(), |child| Some(child.id()))
            .with_context(|| format!("could not launch PTY shell {shell}"))?;
    Ok((master, child))
}

/// Allocate a pseudoterminal whose master and slave are both close-on-exec.
///
/// `openpty(3)` sets close-on-exec on neither descriptor, so before F12 every
/// later child inherited every live job's master and could type into it.
/// Here both descriptors are opened with `O_CLOEXEC`, so there is no window
/// in which another thread's fork can inherit them. Should `posix_openpt`
/// reject `O_CLOEXEC`, the master is opened without it and marked straight
/// after; the descriptor sweep in each xshell child covers that window.
/// The slave still reaches the child's stdio: `Command` `dup2`s it onto
/// descriptors 0 to 2, and `dup2` clears close-on-exec on the copy.
fn open_pty(size: Winsize, terminal: Option<&Termios>) -> Result<(OwnedFd, OwnedFd)> {
    let master = open_pty_master().context("cannot allocate pseudoterminal")?;
    let raw_master = master.as_raw_fd();
    // SAFETY: grantpt(3) and unlockpt(3) act only on the master descriptor passed.
    if unsafe { libc::grantpt(raw_master) } != 0 || unsafe { libc::unlockpt(raw_master) } != 0 {
        return Err(io::Error::last_os_error()).context("cannot unlock pseudoterminal");
    }
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: `name` is writable for the length passed, and ptsname_r(3) writes a
    // NUL-terminated path within it.
    let named = unsafe { ptsname_r(raw_master, name.as_mut_ptr(), name.len()) };
    if named != 0 {
        // glibc returns the error number; macOS returns -1 and sets errno.
        let error = if named < 0 {
            io::Error::last_os_error()
        } else {
            io::Error::from_raw_os_error(named)
        };
        return Err(error).context("cannot name pseudoterminal");
    }
    // SAFETY: ptsname_r succeeded, so `name` holds a NUL-terminated string.
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    // SAFETY: `name` is a valid C string; the returned descriptor is owned below.
    let raw_slave = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if raw_slave < 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("cannot open pseudoterminal {}", name.to_string_lossy()));
    }
    // SAFETY: open succeeded, so `raw_slave` is a new descriptor nothing else owns.
    let slave = unsafe { OwnedFd::from_raw_fd(raw_slave) };
    if let Some(terminal) = terminal {
        tcsetattr(&slave, SetArg::TCSANOW, terminal)
            .context("cannot set pseudoterminal attributes")?;
    }
    set_pty_size(slave.as_raw_fd(), size)?;
    Ok((master, slave))
}

fn open_pty_master() -> io::Result<OwnedFd> {
    let flags = libc::O_RDWR | libc::O_NOCTTY;
    // SAFETY: posix_openpt(3) takes only flags; the returned descriptor is owned below.
    let mut raw = unsafe { libc::posix_openpt(flags | libc::O_CLOEXEC) };
    if raw < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
        // SAFETY: as above, without O_CLOEXEC for a libc that rejects it.
        raw = unsafe { libc::posix_openpt(flags) };
    }
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: posix_openpt succeeded, so `raw` is a new descriptor nothing else owns.
    let master = unsafe { OwnedFd::from_raw_fd(raw) };
    // Idempotent when O_CLOEXEC was honoured; closes the gap when it was not.
    xshell_platform::descriptors::set_cloexec(raw)?;
    Ok(master)
}

#[cfg(not(target_os = "macos"))]
use libc::ptsname_r;

// The libc crate does not bind macOS's ptsname_r(3) (macOS 10.13.4 and
// later), and ptsname(3) returns a static buffer, so it is not thread-safe.
#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn ptsname_r(fd: libc::c_int, buffer: *mut libc::c_char, length: libc::size_t) -> libc::c_int;
}

fn relay(
    master: &OwnedFd,
    mut child: Child,
    terminal_fd: RawFd,
    mut output: impl Write,
    size: Winsize,
) -> Result<ExitStatus> {
    if let Err(error) = relay_bytes(master, terminal_fd, &mut output, size) {
        terminate(&mut child, master);
        return Err(error);
    }
    child.wait().context("cannot wait for PTY command")
}

fn relay_bytes(
    master: &OwnedFd,
    terminal_fd: RawFd,
    mut output: impl Write,
    mut size: Winsize,
) -> Result<()> {
    let master_fd = master.as_raw_fd();
    let mut terminal_open = true;
    let mut master_open = true;
    let mut buffer = vec![0_u8; RELAY_BUFFER_BYTES];

    while master_open {
        if let Some(updated) = terminal_size(terminal_fd)
            && updated != size
        {
            set_pty_size(master_fd, updated)?;
            size = updated;
        }

        let mut descriptors = [
            libc::pollfd {
                fd: terminal_fd,
                events: if terminal_open { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: master_fd,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
        ];
        let timeout = i32::try_from(POLL_INTERVAL.as_millis()).unwrap_or(100);
        // SAFETY: `descriptors` is an initialized array whose length is the count passed.
        let polled =
            unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, timeout) };
        if polled < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error).context("PTY relay poll failed");
            }
        }

        if descriptors[0].revents & libc::POLLIN != 0 {
            // SAFETY: `buffer` is writable for the `buffer.len()` bytes passed; read(2) writes
            // at most that many. A stale descriptor fails rather than touching memory.
            let count =
                unsafe { libc::read(terminal_fd, buffer.as_mut_ptr().cast(), buffer.len() as _) };
            if count > 0 {
                write_all_fd(master_fd, &buffer[..count as usize])?;
            } else if count == 0 {
                terminal_open = false;
            } else {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted
                    && error.kind() != io::ErrorKind::WouldBlock
                {
                    return Err(error).context("cannot read controller terminal");
                }
            }
        }

        if descriptors[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            // SAFETY: `buffer` is writable for the `buffer.len()` bytes passed; read(2) writes
            // at most that many. A stale descriptor fails rather than touching memory.
            let count =
                unsafe { libc::read(master_fd, buffer.as_mut_ptr().cast(), buffer.len() as _) };
            if count > 0 {
                output.write_all(&buffer[..count as usize])?;
                output.flush()?;
            } else if count == 0 {
                master_open = false;
            } else {
                let error = io::Error::last_os_error();
                // Linux PTY masters report EIO after the last slave closes.
                if error.raw_os_error() == Some(libc::EIO) {
                    master_open = false;
                } else if error.kind() != io::ErrorKind::Interrupted
                    && error.kind() != io::ErrorKind::WouldBlock
                {
                    return Err(error).context("cannot read pseudoterminal");
                }
            }
        }
    }
    Ok(())
}

fn terminal_size(descriptor: RawFd) -> Option<Winsize> {
    let mut size = Winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer, and `size` is a valid,
    // writable `winsize`.
    let result = unsafe { libc::ioctl(descriptor, libc::TIOCGWINSZ as _, &mut size) };
    (result == 0 && size.ws_row > 0 && size.ws_col > 0).then_some(size)
}

fn set_pty_size(descriptor: RawFd, size: Winsize) -> Result<()> {
    // SAFETY: TIOCSWINSZ reads one `winsize` through the pointer, and `size` is a valid
    // `winsize`.
    if unsafe { libc::ioctl(descriptor, libc::TIOCSWINSZ as _, &size) } < 0 {
        return Err(io::Error::last_os_error()).context("cannot resize pseudoterminal");
    }
    Ok(())
}

fn write_all_fd(descriptor: RawFd, mut bytes: &[u8]) -> Result<()> {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is readable for the `bytes.len()` bytes passed.
        let count = unsafe { libc::write(descriptor, bytes.as_ptr().cast(), bytes.len()) };
        if count > 0 {
            bytes = &bytes[count as usize..];
            continue;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error).context("cannot write pseudoterminal input");
        }
    }
    Ok(())
}

fn set_nonblocking(descriptor: RawFd) -> Result<()> {
    // SAFETY: fcntl(2) with these commands takes only integers and has no memory-safety
    // preconditions.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error()).context("cannot inspect PTY flags");
    }
    // SAFETY: fcntl(2) with these commands takes only integers and has no memory-safety
    // preconditions.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error()).context("cannot set PTY nonblocking mode");
    }
    Ok(())
}

fn write_available(descriptor: RawFd, bytes: &[u8]) -> Result<usize> {
    if bytes.is_empty() {
        return Ok(0);
    }
    // SAFETY: `bytes` is readable for the `bytes.len()` bytes passed.
    let count = unsafe { libc::write(descriptor, bytes.as_ptr().cast(), bytes.len()) };
    if count >= 0 {
        return Ok(count as usize);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Interrupted || error.kind() == io::ErrorKind::WouldBlock {
        return Ok(0);
    }
    Err(error).context("cannot write remote PTY input")
}

fn read_available(
    descriptor: RawFd,
    output: &mut [u8],
    wait: Duration,
    closed: &mut bool,
) -> Result<usize> {
    if *closed {
        return Ok(0);
    }
    let timeout = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
    let mut poll = libc::pollfd {
        fd: descriptor,
        events: libc::POLLIN | libc::POLLHUP,
        revents: 0,
    };
    // SAFETY: `poll` is one initialized `pollfd`, matching the count of 1.
    let result = unsafe { libc::poll(&mut poll, 1, timeout) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(0);
        }
        return Err(error).context("cannot poll remote PTY output");
    }
    if poll.revents & libc::POLLNVAL != 0 {
        bail!("remote PTY descriptor became invalid");
    }
    if result == 0 || poll.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
        return Ok(0);
    }
    // SAFETY: `output` is writable for the `output.len()` bytes passed; read(2) writes at most
    // that many. A stale descriptor fails rather than touching memory.
    let count = unsafe { libc::read(descriptor, output.as_mut_ptr().cast(), output.len()) };
    if count > 0 {
        return Ok(count as usize);
    }
    if count == 0 {
        *closed = true;
        return Ok(0);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EIO) {
        *closed = true;
        return Ok(0);
    }
    if error.kind() == io::ErrorKind::Interrupted || error.kind() == io::ErrorKind::WouldBlock {
        return Ok(0);
    }
    Err(error).context("cannot read remote PTY output")
}

fn read_terminal_available(descriptor: RawFd, output: &mut [u8]) -> Result<usize> {
    let mut poll = libc::pollfd {
        fd: descriptor,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll` is one initialized `pollfd`, matching the count of 1.
    let result = unsafe { libc::poll(&mut poll, 1, 0) };
    if result <= 0 || poll.revents & libc::POLLIN == 0 {
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error).context("cannot poll controller terminal");
            }
        }
        return Ok(0);
    }
    // SAFETY: `output` is writable for the `output.len()` bytes passed; read(2) writes at most
    // that many. A stale descriptor fails rather than touching memory.
    let count = unsafe { libc::read(descriptor, output.as_mut_ptr().cast(), output.len()) };
    if count >= 0 {
        return Ok(count as usize);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Interrupted || error.kind() == io::ErrorKind::WouldBlock {
        return Ok(0);
    }
    Err(error).context("cannot read controller terminal")
}

/// How long `terminate` waits for a killed command to be reaped.
const TERMINATE_DEADLINE: Duration = Duration::from_secs(5);
/// How long each wait for unread output lasts while `terminate` waits.
const TERMINATE_POLL_MILLISECONDS: libc::c_int = 10;

/// Kill the command's process group and reap the command.
///
/// A killed session leader does not finish exiting until the output its
/// terminal still holds has been read: on macOS it waits in the kernel for
/// that, so a blocking wait here never returned when nobody was reading
/// (F29). The unread output is therefore read and discarded while waiting,
/// and the wait is bounded. If the deadline passes, the command is left
/// unreaped; closing the master, which every caller does next, lets it finish
/// exiting.
fn terminate(child: &mut Child, master: &OwnedFd) {
    let killed_group = i32::try_from(child.id()).is_ok_and(|pid| {
        // `spawn_child` calls setsid(), so the shell leader is also the PTY
        // process-group leader. Kill the group so a pager or pipeline cannot
        // survive after its controller disconnects.
        // SAFETY: kill(2) has no memory-safety preconditions. The child has not been reaped, so
        // neither its pid nor the process group it leads can have been reused.
        (unsafe { libc::kill(-pid, libc::SIGKILL) }) == 0
    });
    if !killed_group {
        let _ = child.kill();
    }
    let deadline = Instant::now() + TERMINATE_DEADLINE;
    loop {
        match child.try_wait() {
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => return,
        }
        if Instant::now() >= deadline {
            return;
        }
        discard_output(master.as_raw_fd(), TERMINATE_POLL_MILLISECONDS);
    }
}

/// Wait up to `wait_milliseconds` for output on a PTY master, then read and
/// discard what is there. When the descriptor has nothing more to give (the
/// other side is closed, or it failed), sleep for the wait instead, so a
/// caller's loop does not spin.
fn discard_output(master: RawFd, wait_milliseconds: libc::c_int) {
    let mut poll = libc::pollfd {
        fd: master,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll` is one initialized `pollfd`, matching the count of 1.
    let result = unsafe { libc::poll(&mut poll, 1, wait_milliseconds) };
    if result == 0 {
        return;
    }
    if result > 0 && poll.revents & libc::POLLIN != 0 {
        let mut discarded = [0_u8; 4096];
        // SAFETY: `discarded` is writable for the `discarded.len()` bytes passed; read(2)
        // writes at most that many. poll reported input, so a blocking descriptor does not
        // block here.
        let count = unsafe { libc::read(master, discarded.as_mut_ptr().cast(), discarded.len()) };
        if count > 0 {
            return;
        }
    }
    std::thread::sleep(Duration::from_millis(wait_milliseconds as u64));
}

struct TerminalGuard {
    descriptor: RawFd,
    original: Option<Termios>,
}

impl TerminalGuard {
    fn enter(descriptor: RawFd, original: Termios) -> Result<Self> {
        let mut raw = original.clone();
        cfmakeraw(&mut raw);
        Self::enter_attributes(descriptor, original, raw)
    }

    fn enter_input_raw(descriptor: RawFd, original: Termios) -> Result<Self> {
        let mut raw_input = original.clone();
        let output_flags = raw_input.output_flags;
        cfmakeraw(&mut raw_input);
        raw_input.output_flags = output_flags;
        Self::enter_attributes(descriptor, original, raw_input)
    }

    fn enter_attributes(descriptor: RawFd, original: Termios, active: Termios) -> Result<Self> {
        // SAFETY: A `TerminalGuard` is only created for a descriptor that outlives it (the
        // process's stdin, or a PTY slave a test holds), and this borrow ends with the call.
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(descriptor) };
        tcsetattr(borrowed, SetArg::TCSANOW, &active).context("cannot set terminal attributes")?;
        Ok(Self {
            descriptor,
            original: Some(original),
        })
    }

    fn restore(&mut self) -> Result<()> {
        let Some(original) = self.original.take() else {
            return Ok(());
        };
        // SAFETY: A `TerminalGuard` is only created for a descriptor that outlives it (the
        // process's stdin, or a PTY slave a test holds), and this borrow ends with the call.
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(self.descriptor) };
        tcsetattr(borrowed, SetArg::TCSANOW, &original)
            .context("cannot restore terminal attributes")
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod inset_tests {
    use super::*;

    #[test]
    fn output_is_set_in_outside_the_alternate_screen() {
        let mut output = InsetOutput::new(Vec::new(), 2);
        output.feed(b"one\r\ntwo\r\n").unwrap();
        assert_eq!(output.inner, b"\x1b[2Cone\r\x1b[2C\ntwo\r\x1b[2C\n");
        // Tabs reach the program's own stops, counted from the inset edge.
        let mut output = InsetOutput::new(Vec::new(), 2);
        output.feed(b"Desktop\tlogseq\r\n").unwrap();
        assert_eq!(output.inner, b"\x1b[2CDesktop logseq\r\x1b[2C\n");
        // An editor's screen passes through untouched; the mode can arrive
        // split across reads.
        let mut output = InsetOutput::new(Vec::new(), 2);
        assert!(!output.feed(b"\x1b[?10").unwrap());
        assert!(output.feed(b"49hvim\rdraws").unwrap());
        assert!(output.alternate);
        assert_eq!(output.inner, b"\x1b[?1049hvim\rdraws");
        assert!(output.feed(b"\x1b[?1049l").unwrap());
        assert!(!output.alternate);
    }

    #[test]
    fn the_command_is_told_a_narrower_terminal() {
        let size = Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let inset = Inset { left: 2, right: 2 };
        assert_eq!(inset.applied(size).ws_col, 96);
        assert_eq!(Inset::default().applied(size).ws_col, 100);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::pty::{OpenptyResult, openpty};
    use nix::sys::termios::{LocalFlags, OutputFlags};
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use tempfile::TempDir;

    #[test]
    fn parses_and_routes_configurable_escape_prefix() {
        let prefix = parse_escape_prefix("Ctrl-]").unwrap();
        assert_eq!(prefix, 0x1d);
        let mut pending = false;
        assert_eq!(
            route_escape_input(b"abc", prefix, &mut pending),
            (b"abc".to_vec(), None)
        );
        assert_eq!(
            route_escape_input(&[prefix], prefix, &mut pending),
            (Vec::new(), None)
        );
        assert!(pending);
        assert_eq!(
            route_escape_input(b"d", prefix, &mut pending),
            (Vec::new(), Some(ControllerAction::Detach))
        );
        assert_eq!(
            route_escape_input(&[prefix, prefix], prefix, &mut pending),
            (vec![prefix], None)
        );
        assert!(parse_escape_prefix("not-a-key").is_err());
    }

    /// Prefixes that take over a terminal function stay configurable, but every
    /// one of them must be reportable so the CLI can warn instead of letting the
    /// key quietly stop working.
    #[test]
    fn escape_prefixes_that_take_over_a_terminal_function_are_named() {
        let shadowed =
            |configured: &str| shadowed_terminal_key(parse_escape_prefix(configured).unwrap());

        assert_eq!(shadowed("ctrl-c"), Some("Ctrl-C (interrupt)"));
        assert_eq!(shadowed("ctrl-d"), Some("Ctrl-D (end of input)"));
        assert_eq!(shadowed("ctrl-h"), Some("Backspace"));
        assert_eq!(shadowed("ctrl-i"), Some("Tab (completion)"));
        assert_eq!(shadowed("ctrl-m"), Some("Enter (submit)"));
        assert_eq!(shadowed("ctrl-["), Some("Esc"));

        // The shipped default and other ordinary choices shadow nothing.
        assert_eq!(shadowed("ctrl-]"), None);
        assert_eq!(shadowed("ctrl-a"), None);
        assert_eq!(shadowed("ctrl-x"), None);
        assert_eq!(shadowed("x"), None);
    }

    /// The prefix is still routed normally after a warning: choosing a shadowing
    /// key degrades that key, it does not disable the controller.
    #[test]
    fn a_shadowing_prefix_still_routes_controller_actions() {
        let prefix = parse_escape_prefix("ctrl-m").unwrap();
        assert_eq!(prefix, 0x0d);
        assert!(shadowed_terminal_key(prefix).is_some());

        let mut pending = false;
        assert_eq!(
            route_escape_input(&[prefix], prefix, &mut pending),
            (Vec::new(), None)
        );
        assert!(pending);
        assert_eq!(
            route_escape_input(b"d", prefix, &mut pending),
            (Vec::new(), Some(ControllerAction::Detach))
        );

        // Doubling it still sends the literal byte through, so Enter remains
        // reachable as prefix-prefix.
        assert_eq!(
            route_escape_input(&[prefix, prefix], prefix, &mut pending),
            (vec![prefix], None)
        );
    }

    #[test]
    fn controller_input_preserves_output_processing_while_making_input_raw() {
        let OpenptyResult { master, slave } = openpty(None, None).unwrap();
        let mut original = tcgetattr(slave.as_fd()).unwrap();
        original
            .output_flags
            .insert(OutputFlags::OPOST | OutputFlags::ONLCR);
        tcsetattr(slave.as_fd(), SetArg::TCSANOW, &original).unwrap();

        let guard = TerminalGuard::enter_input_raw(slave.as_raw_fd(), original.clone()).unwrap();
        let active = tcgetattr(slave.as_fd()).unwrap();
        assert_eq!(active.output_flags, original.output_flags);
        assert!(!active.local_flags.contains(LocalFlags::ICANON));
        assert!(!active.local_flags.contains(LocalFlags::ECHO));

        let mut terminal_output = File::from(slave.try_clone().unwrap());
        terminal_output.write_all(b"first\nsecond").unwrap();
        let mut controller = File::from(master);
        let mut rendered = [0_u8; 13];
        controller.read_exact(&mut rendered).unwrap();
        assert_eq!(&rendered, b"first\r\nsecond");

        drop(guard);
        let restored = tcgetattr(slave.as_fd()).unwrap();
        assert_eq!(restored.output_flags, original.output_flags);
        assert!(restored.local_flags.contains(LocalFlags::ICANON));
        assert!(restored.local_flags.contains(LocalFlags::ECHO));
    }

    /// F20: bytes typed before an approval prompt is drawn are thrown away,
    /// and keys typed afterwards still arrive.
    #[test]
    fn f20_typeahead_before_a_prompt_is_discarded() {
        let OpenptyResult { master, slave } = openpty(None, None).unwrap();
        let original = tcgetattr(slave.as_fd()).unwrap();
        let guard = TerminalGuard::enter_input_raw(slave.as_raw_fd(), original).unwrap();
        let mut controller = ControllerInput {
            descriptor: slave.as_raw_fd(),
            guard,
            escape_prefix: 0x1d,
            prefix_pending: false,
        };
        let mut keyboard = File::from(master);

        // Typed while the agent works, including a dangling escape prefix.
        keyboard.write_all(b"why y\r\x1d").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut readable = libc::pollfd {
            fd: slave.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd, matching the count of 1.
        while unsafe { libc::poll(&mut readable, 1, 10) } == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "typeahead never arrived"
            );
        }
        controller.discard_pending().unwrap();
        assert_eq!(
            controller.read(Duration::from_millis(50)).unwrap(),
            (Vec::new(), None),
            "typeahead survived the flush"
        );
        assert!(!controller.prefix_pending);

        keyboard.write_all(b"n").unwrap();
        let mut answer = Vec::new();
        while answer.is_empty() {
            assert!(std::time::Instant::now() < deadline, "answer never arrived");
            answer = controller.read(Duration::from_millis(50)).unwrap().0;
        }
        assert_eq!(answer, b"n");
    }

    /// F20: the line-mode prompt discards a whole typed-ahead line.
    #[test]
    fn f20_discard_drops_a_typed_ahead_canonical_line() {
        let OpenptyResult { master, slave } = openpty(None, None).unwrap();
        let mut keyboard = File::from(master);
        keyboard.write_all(b"y\n").unwrap();
        let mut readable = libc::pollfd {
            fd: slave.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd, matching the count of 1.
        assert_eq!(unsafe { libc::poll(&mut readable, 1, 2000) }, 1);
        discard_terminal_input(slave.as_raw_fd()).unwrap();
        readable.revents = 0;
        // SAFETY: as above.
        assert_eq!(unsafe { libc::poll(&mut readable, 1, 50) }, 0);
    }

    #[test]
    fn completed_transport_is_read_before_the_initial_resize() {
        let OpenptyResult { master, slave } = openpty(None, None).unwrap();
        let (transport, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"exit-ready").unwrap();
        let mut sent = false;
        let outcome = relay_duplex_inner(
            slave.as_raw_fd(),
            transport.as_raw_fd(),
            0x1d,
            Inset::default(),
            Vec::new(),
            &mut |_| {
                sent = true;
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed").into())
            },
            &mut || Ok(DuplexPtyEvent::Exit("exit status: 0".into())),
        )
        .unwrap();
        drop(master);
        assert_eq!(outcome, DuplexPtyOutcome::Exited("exit status: 0".into()));
        assert!(!sent);
    }

    #[test]
    fn recognizes_wrapped_closed_transport_errors() {
        let error = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "closed",
        ))
        .context("cannot send resize");
        assert!(is_closed_transport(&error));
    }

    #[test]
    fn spawned_command_has_a_tty_and_requested_cwd() {
        let temporary = TempDir::new().unwrap();
        let size = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (master, mut child) = spawn_child(
            "test -t 0 && printf 'tty\\n'; read value; printf 'got:%s\\n' \"$value\"; stty size; pwd",
            temporary.path(),
            None,
            size,
            None,
        )
        .unwrap();
        let mut reader = File::from(master);
        reader.write_all(b"hello\n").unwrap();
        let mut output = String::new();
        reader.read_to_string(&mut output).unwrap_or_else(|error| {
            assert_eq!(error.raw_os_error(), Some(libc::EIO));
            0
        });
        assert!(child.wait().unwrap().success());
        assert!(output.contains("tty"));
        assert!(output.contains("got:hello"));
        assert!(output.contains("24 80"));
        assert!(output.contains(temporary.path().to_str().unwrap()));
    }

    /// Run in a child copy of this test binary, so the environment can be
    /// set without changing this process's own.
    #[test]
    fn f27_an_interactive_command_gets_no_credential_or_xshell_setting() {
        const CHILD: &str = "XSHELL_F27_PTY_CHILD";
        if let Some(ran) = env::var_os(CHILD) {
            xshell_platform::environment::protect_credential_variable("F27_PROVIDER_KEY");
            let temporary = TempDir::new().unwrap();
            let size = Winsize {
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let (master, mut child) =
                spawn_child("env", temporary.path(), None, size, None).unwrap();
            let mut output = String::new();
            File::from(master)
                .read_to_string(&mut output)
                .unwrap_or_else(|error| {
                    assert_eq!(error.raw_os_error(), Some(libc::EIO));
                    0
                });
            assert!(child.wait().unwrap().success());
            assert!(!output.contains("provider-secret-f27"), "{output}");
            assert!(!output.contains("xshell-setting-f27"), "{output}");
            assert!(output.contains("user-variable-f27"), "{output}");
            assert!(output.contains("XSHELL_COLOR=never"), "{output}");
            std::fs::write(ran, "ran").unwrap();
            return;
        }
        let temporary = TempDir::new().unwrap();
        let ran = temporary.path().join("ran");
        let status = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::f27_an_interactive_command_gets_no_credential_or_xshell_setting",
                "--nocapture",
            ])
            .env(CHILD, &ran)
            .env("F27_PROVIDER_KEY", "provider-secret-f27")
            .env("XSHELL_F27_SETTING", "xshell-setting-f27")
            .env("F27_USER_VARIABLE", "user-variable-f27")
            .env("XSHELL_COLOR", "never")
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "the F27 probe failed: {status}");
        assert!(ran.exists(), "the F27 probe did not run");
    }

    #[test]
    fn remote_process_exchanges_bounded_binary_chunks() {
        let temporary = TempDir::new().unwrap();
        let mut process = RemotePtyProcess::spawn(
            "read value; printf 'got:%s\\n' \"$value\"; stty size",
            temporary.path(),
            PtySize {
                rows: 25,
                columns: 90,
            },
            Some("xterm-256color"),
        )
        .unwrap();
        let mut pending = b"remote\n".to_vec();
        let mut output = Vec::new();
        let status = loop {
            let chunk = process
                .exchange(
                    &pending,
                    PtySize {
                        rows: 30,
                        columns: 100,
                    },
                    Duration::from_millis(100),
                    64 * 1024,
                )
                .unwrap();
            pending.drain(..chunk.input_accepted);
            output.extend_from_slice(&chunk.output);
            if let Some(status) = chunk.status {
                break status;
            }
        };
        let output = String::from_utf8_lossy(&output);
        assert!(output.contains("got:remote"));
        assert!(output.contains("30 100"));
        assert_eq!(status, "exit status: 0");
    }

    /// Terminate `process` on another thread and say whether that finished
    /// within `deadline`.
    fn terminates_within(mut process: RemotePtyProcess, deadline: Duration) -> bool {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            process.terminate();
            let _ = done.send(());
        });
        finished.recv_timeout(deadline).is_ok()
    }

    /// Whether process `pid` exists, as a running process or an unreaped one.
    fn process_exists(pid: u32) -> bool {
        // SAFETY: kill(2) with signal 0 only checks for the process.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    #[test]
    fn f26_a_command_is_not_reaped_while_its_terminal_is_open() {
        let temporary = TempDir::new().unwrap();
        // The shell exits at once and leaves a child holding the terminal.
        // On Linux that keeps the terminal open. macOS takes the terminal
        // from the child when the shell exits, so there it closes.
        let mut process = RemotePtyProcess::spawn(
            "trap '' HUP; sleep 30 & exit 3",
            temporary.path(),
            PtySize::default(),
            None,
        )
        .unwrap();
        let shell = process.child.id();
        let (_, status) = drain_until(&mut process, Vec::new(), Duration::from_secs(1), |_| false);
        // Either the terminal closed and the shell was reaped, or neither:
        // an exited shell keeps its process id for as long as the terminal
        // is open.
        assert_eq!(status.is_none(), process_exists(shell), "{status:?}");
        assert_eq!(status, process.exit_status);
        if cfg!(target_os = "linux") {
            assert_eq!(status, None);
        }

        process.terminate();
        assert!(process.exit_status.is_some());
        assert!(!process_exists(shell), "the shell was not reaped");
        // A second call signals nothing: the id is no longer the shell's.
        process.terminate();
    }

    #[test]
    fn f26_terminating_a_running_command_reaps_it_once() {
        let temporary = TempDir::new().unwrap();
        let mut process =
            RemotePtyProcess::spawn("sleep 30", temporary.path(), PtySize::default(), None)
                .unwrap();
        let shell = process.child.id();
        let (_, status) = drain_until(&mut process, Vec::new(), Duration::from_millis(200), |_| {
            false
        });
        assert_eq!(status, None);
        assert!(process_exists(shell));
        process.terminate();
        assert_eq!(process.exit_status.as_deref(), Some("terminated"));
        assert!(!process_exists(shell), "the command was not reaped");
        process.terminate();
        assert_eq!(process.exit_status.as_deref(), Some("terminated"));
    }

    #[test]
    fn f26_a_finished_command_reports_its_status_once_its_terminal_closes() {
        let temporary = TempDir::new().unwrap();
        let mut process =
            RemotePtyProcess::spawn("exit 3", temporary.path(), PtySize::default(), None).unwrap();
        let (_, status) = drain_until(&mut process, Vec::new(), Duration::from_secs(5), |_| false);
        assert_eq!(status.as_deref(), Some("exit status: 3"));
        assert!(!process_exists(process.child.id()));
    }

    #[test]
    fn f29_a_job_with_unread_output_is_terminated_within_a_deadline() {
        let temporary = TempDir::new().unwrap();
        // Nothing reads the job's output, so the pseudoterminal's output queue
        // fills and the job blocks in write.
        // The last command leaves a writer outside the killed process group.
        for command in [
            "yes",
            "yes & yes & wait",
            "trap '' HUP; yes | cat",
            "(set -m; yes &); sleep 60",
        ] {
            let process =
                RemotePtyProcess::spawn(command, temporary.path(), PtySize::default(), None)
                    .unwrap();
            std::thread::sleep(Duration::from_millis(500));
            // Shorter than `TERMINATE_DEADLINE`, so giving up on the wait
            // does not pass for reaping the command.
            assert!(
                terminates_within(process, Duration::from_secs(3)),
                "terminating {command:?} did not finish"
            );
        }
    }

    fn pty_cloexec(fd: RawFd) -> bool {
        // SAFETY: fcntl(F_GETFD) only queries the descriptor flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        flags >= 0 && flags & libc::FD_CLOEXEC != 0
    }

    #[test]
    fn f12_pty_master_and_slave_are_close_on_exec() {
        let (master, slave) = open_pty(Winsize::from(PtySize::default()), None).unwrap();
        assert!(pty_cloexec(master.as_raw_fd()));
        assert!(pty_cloexec(slave.as_raw_fd()));
    }

    /// Exchange with `process` until `done` holds for its output so far, it
    /// exits, or `deadline` passes.
    fn drain_until(
        process: &mut RemotePtyProcess,
        mut input: Vec<u8>,
        deadline: Duration,
        done: impl Fn(&str) -> bool,
    ) -> (String, Option<String>) {
        let start = std::time::Instant::now();
        let mut output = Vec::new();
        loop {
            let chunk = process
                .exchange(
                    &input,
                    PtySize::default(),
                    Duration::from_millis(50),
                    64 * 1024,
                )
                .unwrap();
            input.drain(..chunk.input_accepted);
            output.extend_from_slice(&chunk.output);
            let text = String::from_utf8_lossy(&output).into_owned();
            if chunk.status.is_some() || done(&text) || start.elapsed() > deadline {
                return (text, chunk.status);
            }
        }
    }

    #[test]
    fn f12_a_second_pty_job_cannot_reach_the_first_jobs_master() {
        let temporary = TempDir::new().unwrap();
        let mut first = RemotePtyProcess::spawn(
            "printf 'ready\\n'; read value; printf 'got:%s\\n' \"$value\"",
            temporary.path(),
            PtySize::default(),
            None,
        )
        .unwrap();
        let (ready, _) = drain_until(&mut first, Vec::new(), Duration::from_secs(10), |text| {
            text.contains("ready")
        });
        assert!(
            ready.contains("ready"),
            "first job did not start: {ready:?}"
        );
        let first_master = first.master.as_raw_fd();

        // The second job looks for the first job's master by number, reports
        // any terminal above stdio, and tries the attack from the finding:
        // typing into every descriptor it holds. It runs under /bin/sh so
        // the descriptors a login shell keeps for itself do not count.
        let script = temporary.path().join("probe.sh");
        std::fs::write(
            &script,
            format!(
                "if [ -e /dev/fd/{first_master} ]; then echo leak:{first_master}; fi\n\
                 for f in /dev/fd/*; do\n\
                 n=${{f##*/}}\n\
                 [ \"$n\" -gt 2 ] || continue\n\
                 if [ -t \"$n\" ]; then echo tty:$n; fi\n\
                 {{ echo INJECTED >\"$f\"; }} 2>/dev/null\n\
                 done\n\
                 echo swept\n"
            ),
        )
        .unwrap();
        let probe = format!("exec /bin/sh {}", script.display());
        let mut second =
            RemotePtyProcess::spawn(&probe, temporary.path(), PtySize::default(), None).unwrap();
        let (second_output, status) =
            drain_until(&mut second, Vec::new(), Duration::from_secs(10), |_| false);

        // The first job reads its next line from its own terminal; it must
        // be the one we send, not the second job's injection. Drain it to
        // exit before asserting, so a failure does not leave a job blocked
        // flushing undrained output while its process is reaped.
        let (first_output, _) = drain_until(
            &mut first,
            b"genuine\n".to_vec(),
            Duration::from_secs(10),
            |_| false,
        );
        drop(first);
        drop(second);
        assert_eq!(status.as_deref(), Some("exit status: 0"), "{second_output}");
        assert!(second_output.contains("swept"), "{second_output}");
        assert!(!second_output.contains("leak:"), "{second_output}");
        assert!(!second_output.contains("tty:"), "{second_output}");
        assert!(first_output.contains("got:genuine"), "{first_output}");
        assert!(!first_output.contains("INJECTED"), "{first_output}");
    }

    #[test]
    fn controller_relay_forwards_pending_input_and_output() {
        let size = Winsize {
            ws_row: 27,
            ws_col: 91,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let OpenptyResult { master, slave } = openpty(Some(&size), None).unwrap();
        let mut controller = File::from(master);
        controller.write_all(b"answer\n").unwrap();
        let mut output = Vec::new();
        let mut called = false;
        let status = relay_remote_inner(
            slave.as_raw_fd(),
            &mut output,
            &mut |input, observed_size, wait| {
                assert_eq!(input, b"answer\n");
                assert_eq!(
                    observed_size,
                    PtySize {
                        rows: 27,
                        columns: 91
                    }
                );
                assert_eq!(wait, REMOTE_WAIT);
                called = true;
                Ok(RemotePtyChunk {
                    output: b"rendered".to_vec(),
                    input_accepted: input.len(),
                    status: Some("exit status: 0".into()),
                })
            },
        )
        .unwrap();
        assert!(called);
        assert_eq!(output, b"rendered");
        assert_eq!(status, "exit status: 0");
    }
}
