use std::{
    collections::{HashMap, HashSet, VecDeque},
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use crate::{
    channel::{CHANNELS_CAPABILITY, ChannelReceipt, ChannelSet},
    daemon_protocol::{
        DaemonHistoryMatch, DaemonHistorySearchHit, DaemonRequest, DaemonResponse, DaemonSession,
        Frame, FrameKind, HISTORY_SEARCH_CAPABILITY, LINEAGE_CAPABILITY, OpenStream,
        PARENT_ALERT_CAPABILITY, PROTOCOL_VERSION, ParentAlert, Trigger, stream,
    },
    debug,
    model::{
        AgentKind, DirectoryListing, FileListing, FilePreview, Target, TaskProgress, Transport,
    },
    relay::{RELAY_CAPABILITY, RelayAnswer, RelayJob, RelayPeer},
    talk::{
        DIRECT_CAPABILITY, TALK_CAPABILITY, TalkBatch, TalkDeliver, TalkDraft, TalkFilter,
        TalkMessage, TalkPage, TalkState, TalkVector,
    },
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
/// How long a bootstrap read may wait for the target to say anything.
///
/// Everything between spawning ssh and the framed handshake is one line on a
/// pipe — the first status line, the answer to a companion pull, the word that
/// an install finished — while [`REQUEST_TIMEOUT`] only starts with the first
/// framed request. ssh's own ConnectTimeout and ServerAlive options bound the
/// transport, not a remote process that accepted the connection and then said
/// nothing: a hung home directory, a login rc that never returns, a stalled
/// `protocol-version`. With no deadline here one such machine holds the
/// per-target connect lock forever, so later scans, launches and attaches
/// queue behind a connection that will never be made, and the user is handed
/// no error to act on.
///
/// Half a minute covers ssh's whole connect budget — three attempts of five
/// seconds — with room for the remote shell to start.
#[cfg(not(test))]
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(30);
/// The same deadline in the test build, which cannot spend half a minute
/// proving that a read with nothing behind it comes back at all. The wiring is
/// the one the thirty seconds above govern; only the number is shorter.
#[cfg(test)]
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the target's own companion fetch may take before the controller
/// stops waiting for the PULL reply.
///
/// This is the one bootstrap read with real work behind it: the bootstrap
/// script fetches the asset itself before it answers, bounded on the target by
/// `curl --max-time 120` (or wget's own timeouts). The deadline here has to
/// outlast that download instead of cutting a slow but working link off in the
/// middle of it, which is why it is not [`BOOTSTRAP_TIMEOUT`].
const COMPANION_PULL_TIMEOUT: Duration = Duration::from_secs(150);
/// How long the companion push may stand still before the connection is
/// abandoned.
///
/// The pushed asset is up to ~10 MB, so this is a stall guard and not a total
/// cap: a slow but working link is allowed to finish. A pipe write has no
/// deadline of its own, though, and this write is what the connect thread is
/// parked on. A remote that answered HAVE/NEED and then stopped draining
/// stdin — the target's `head -c` stuck on a full disk, a login wrapper that
/// consumes nothing, a hung ssh channel — fills the pipe, and without a stall
/// guard the write never returns, holding the per-target connect lock forever.
///
/// The guard can only see progress that the writer has published, and a
/// blocking pipe does not acknowledge a write until the remote has drained the
/// whole buffer. So the smallest rate this can tell from a dead link is
/// [`COMPANION_PUSH_CHUNK`] per this deadline, which is why the push hands the
/// pipe pieces far smaller than the read buffer.
#[cfg(not(test))]
const COMPANION_PUSH_STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// The same stall guard in the test build, which cannot spend a minute
/// proving that a push with a remote that stopped reading comes back at all.
#[cfg(test)]
const COMPANION_PUSH_STALL_TIMEOUT: Duration = Duration::from_millis(500);
/// How many bytes the push hands the pipe at a time.
///
/// A blocking pipe accepts a write only once the remote has drained the whole
/// buffer, so the writer can publish progress no faster than one chunk per
/// round trip through the pipe. A whole 64 KiB read is therefore invisible
/// until all 64 KiB is gone: a link slower than 64 KiB per
/// [`COMPANION_PUSH_STALL_TIMEOUT`] (~1 KiB/s in production) looks exactly
/// like a dead one and a working upload is aborted. At 4 KiB the floor drops
/// to ~68 B/s, and a 10 MB asset still costs only a few thousand writes.
const COMPANION_PUSH_CHUNK: usize = 4 * 1024;
/// How often the push's published byte count is read while waiting for the
/// remote to take more bytes.
const COMPANION_PUSH_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// How often a bootstrap that has already stopped talking is checked for exit.
const BOOTSTRAP_REAP_INTERVAL: Duration = Duration::from_millis(10);
/// Keeping standing watches on session screens.
const TRIGGERS_CAPABILITY: &str = "triggers-v1";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// Bytes the outbound frame queue may hold before producers wait. Large enough
/// that an upload keeps several 64 KiB chunks in flight, small enough that a
/// stalled link cannot buffer a whole file in memory.
const WRITE_QUEUE_LIMIT: usize = 4 * 1024 * 1024;
/// How long a producer waits for queue room before reporting the link as
/// backed up. Keystrokes and resizes come from the render loop, so they must
/// fail loudly instead of blocking the UI forever.
const WRITE_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
/// Lines of the local bridge's stderr kept for a failed connection to quote.
/// Its complaint is one `muxloomd: ...` line with the whole error chain on it.
const LOCAL_BRIDGE_COMPLAINTS: usize = 8;
/// How long a failed local connection waits for that complaint to arrive: the
/// handshake notices the closed pipe before the reader thread has drained it.
const LOCAL_BRIDGE_COMPLAINT_GRACE: Duration = Duration::from_millis(100);
const COMPANION_RELEASE_ROOT: &str =
    "https://github.com/MarsTechHAN/Muxloom/releases/latest/download";
/// The rolling tag's name, as the asset URL and the cache directory both spell
/// it. Named here rather than taken from the updater because the companion
/// build has no updater in it; the two are held together by a test.
const COMPANION_NIGHTLY_STREAM: &str = "nightly";
/// Where the rolling nightly hangs its assets. `releases/latest` skips it on
/// purpose - it is a prerelease - which is why a nightly controller has to ask
/// for it by name.
const COMPANION_NIGHTLY_ROOT: &str =
    "https://github.com/MarsTechHAN/Muxloom/releases/download/nightly";
/// How long the release lookup that gates a companion decision may take.
///
/// It runs before a target can be reached, so a network with no route to
/// GitHub has to fail in seconds and let the checksum-verified cache answer.
/// The ordinary request budget — three attempts of a minute each — is what a
/// chat API gets; here it turned every launch into minutes of "Checking…".
#[cfg(feature = "controller")]
const COMPANION_RELEASE_LOOKUP_SECS: u64 = 10;

#[derive(Debug, Clone)]
pub struct BridgeOptions {
    pub connect_timeout_secs: u64,
    pub command: String,
    pub reverse_tunnel: String,
    pub bootstrap_binary: String,
    pub download_environment: Vec<(String, String)>,
    /// The host's configured environment as the host itself sees it, for the
    /// work a target does on its own behalf — pulling its companion down from
    /// the release rather than waiting for us to push it.
    pub remote_environment: Vec<(String, String)>,
}

impl Default for BridgeOptions {
    fn default() -> Self {
        Self {
            connect_timeout_secs: 5,
            command: "muxloomd".into(),
            reverse_tunnel: String::new(),
            bootstrap_binary: String::new(),
            download_environment: Vec::new(),
            remote_environment: Vec::new(),
        }
    }
}

/// An explicit refusal returned by a live `muxloomd` (`DaemonResponse::Error`),
/// as distinct from a transport or bridge availability failure.
#[derive(Debug, Clone)]
pub struct DaemonRefusal(pub String);

impl std::fmt::Display for DaemonRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DaemonRefusal {}

#[derive(Debug)]
enum RequestError {
    Daemon(String),
    Transport(String),
}

#[derive(Debug)]
struct PendingRequest {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    data: Vec<u8>,
    sender: mpsc::Sender<Result<BridgeReply, RequestError>>,
}

#[derive(Debug)]
struct BridgeReply {
    response: DaemonResponse,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct BridgeHistory {
    pub bytes: Vec<u8>,
    pub total_lines: usize,
    pub columns: u16,
    pub rows: u16,
    pub offset_from_bottom: usize,
    /// Whether the daemon answered in rendered rows. A daemon that only reads
    /// raw log lines leaves this false, whatever was asked for.
    pub rendered: bool,
    /// Whether the read reached the beginning of the log, so `total_lines`
    /// measures the session rather than how far this page happened to reach.
    /// A daemon that predates the field leaves this false.
    pub reached_start: bool,
    /// Whether the session is on the alternate screen, where nothing it draws
    /// scrolls into history. A daemon that predates the field leaves this
    /// false.
    pub alternate_screen: bool,
}

struct ConnectionState {
    target: String,
    writer: Arc<FrameWriter>,
    child: Mutex<Option<Child>>,
    pending: Mutex<HashMap<u64, PendingRequest>>,
    streams: Mutex<HashMap<u32, mpsc::Sender<StreamEvent>>>,
    next_request: AtomicU64,
    next_stream: AtomicU64,
    alive: AtomicBool,
    capabilities: Mutex<HashSet<String>>,
    /// The running daemon's version from its Hello, for the update indicator.
    daemon_version: Mutex<Option<String>>,
    /// The running daemon's full generation stamp from the same Hello, which
    /// tells two builds of one version apart. Empty from a daemon too old to
    /// send one; the indicator falls back to the version there.
    daemon_generation: Mutex<Option<String>>,
    /// Smoothed round-trip latency in milliseconds measured across lightweight
    /// bridge RPCs, used by the viewer to scale background polling on slow SSH
    /// links without adding extra ping traffic.
    smoothed_rtt_ms: AtomicU64,
}

/// Outbound side of one bridge connection. Frames are queued into a high-priority
/// interactive lane (PTY keystrokes, stream control, heartbeats, and directory /
/// profile lookups) and a bulk lane (file uploads and background syncs) drained
/// with fair 8:1 priority so typing and path browsing never stall behind bulk
/// transfers on weak networks.
#[derive(Debug, Default)]
struct FrameWriter {
    queue: Mutex<FrameQueue>,
    /// Signals the writer thread that frames are waiting.
    pending: Condvar,
    /// Signals producers that the queue has room again.
    drained: Condvar,
}

#[derive(Debug, Default)]
struct FrameQueue {
    high: VecDeque<Frame>,
    bulk: VecDeque<Frame>,
    high_streak: u8,
    bytes: usize,
    closed: bool,
}

fn is_interactive_frame(frame: &Frame) -> bool {
    match frame.kind {
        FrameKind::Heartbeat
        | FrameKind::WindowUpdate
        | FrameKind::CloseStream
        | FrameKind::OpenStream => true,
        FrameKind::Data => {
            frame.stream_id >= stream::PTY_BASE && frame.stream_id < stream::FILE_BASE
        }
        FrameKind::Request | FrameKind::Response | FrameKind::Error => false,
    }
}

fn is_interactive_request(request: &DaemonRequest) -> bool {
    matches!(
        request,
        DaemonRequest::Hello { .. }
            | DaemonRequest::Ping
            | DaemonRequest::Status
            | DaemonRequest::SendInput { .. }
            | DaemonRequest::Resize { .. }
            | DaemonRequest::Launch { .. }
            | DaemonRequest::ListDirectory { .. }
            | DaemonRequest::ListFiles { .. }
            | DaemonRequest::PreviewFile { .. }
            | DaemonRequest::ListThreads { .. }
            | DaemonRequest::ListProfiles { refresh: false }
            | DaemonRequest::RenameProfile { .. }
            | DaemonRequest::CreateProfile { .. }
            | DaemonRequest::DeleteProfile { .. }
            | DaemonRequest::SetActiveProfile { .. }
            | DaemonRequest::SetSessionProfileAuto { .. }
            | DaemonRequest::SetLabel { .. }
    )
}

fn request_measures_rtt(request: &DaemonRequest) -> bool {
    matches!(
        request,
        DaemonRequest::Hello { .. }
            | DaemonRequest::Ping
            | DaemonRequest::Status
            | DaemonRequest::ListSessions { .. }
            | DaemonRequest::Lineage
            | DaemonRequest::ListDirectory { .. }
            | DaemonRequest::ListFiles { .. }
            | DaemonRequest::DrainAlerts
            | DaemonRequest::RelayPoll { .. }
            | DaemonRequest::TalkStatus { .. }
    )
}

impl FrameWriter {
    /// Queue one frame using its default lane classification.
    fn send(&self, frame: Frame) -> Result<()> {
        let high = is_interactive_frame(&frame);
        self.send_priority(frame, high)
    }

    /// Queue one frame onto either the `high` interactive lane or the `bulk`
    /// background lane. Returns once accepted for writing.
    fn send_priority(&self, frame: Frame, high_priority: bool) -> Result<()> {
        let size = frame.payload.len() + crate::daemon_protocol::HEADER_LEN;
        let deadline = Instant::now() + WRITE_QUEUE_TIMEOUT;
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A single oversized frame is always admitted once the queue is empty,
        // so an upload chunk larger than the limit cannot deadlock.
        while !queue.closed && queue.bytes > 0 && queue.bytes + size > WRITE_QUEUE_LIMIT {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("muxloomd bridge write queue is full");
            }
            let (next, _) = self
                .drained
                .wait_timeout(queue, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue = next;
        }
        if queue.closed {
            bail!("muxloomd bridge writer has stopped");
        }
        queue.bytes += size;
        if high_priority {
            queue.high.push_back(frame);
        } else {
            queue.bulk.push_back(frame);
        }
        self.pending.notify_one();
        Ok(())
    }

    /// Stop accepting frames and wake everyone waiting on the queue.
    fn close(&self) {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed = true;
        self.pending.notify_all();
        self.drained.notify_all();
    }

    fn next_frame(&self) -> Option<Frame> {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            let take_high =
                !queue.high.is_empty() && (queue.bulk.is_empty() || queue.high_streak < 8);
            if take_high {
                queue.high_streak = queue.high_streak.saturating_add(1);
                return queue.high.pop_front();
            }
            if let Some(frame) = queue.bulk.pop_front() {
                queue.high_streak = 0;
                return Some(frame);
            }
            if let Some(frame) = queue.high.pop_front() {
                queue.high_streak = 1;
                return Some(frame);
            }
            if queue.closed {
                return None;
            }
            queue = self
                .pending
                .wait(queue)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn release(&self, size: usize) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.bytes = queue.bytes.saturating_sub(size);
        self.drained.notify_all();
    }
}

fn spawn_writer(
    writer: Arc<FrameWriter>,
    state: Weak<ConnectionState>,
    mut sink: impl Write + Send + 'static,
) {
    thread::spawn(move || {
        while let Some(frame) = writer.next_frame() {
            let size = frame.payload.len() + crate::daemon_protocol::HEADER_LEN;
            let result = frame.write_to(&mut sink);
            writer.release(size);
            if let Err(error) = result {
                writer.close();
                if let Some(state) = state.upgrade() {
                    debug::log(
                        "bridge",
                        format!("target={} writer stopped: {error}", state.target),
                    );
                    state.fail_all(error.to_string());
                }
                return;
            }
        }
    });
}

#[derive(Debug)]
enum StreamEvent {
    Data(Vec<u8>),
    Closed,
    Error(String),
}

pub struct BridgeStream {
    state: Arc<ConnectionState>,
    stream_id: u32,
    events: mpsc::Receiver<StreamEvent>,
    closed: bool,
}

impl BridgeStream {
    pub fn try_read(&mut self) -> Option<Vec<u8>> {
        self.try_read_result().ok().flatten()
    }

    pub fn try_read_result(&mut self) -> Result<Option<Vec<u8>>> {
        match self.events.try_recv() {
            Ok(StreamEvent::Data(bytes)) => Ok(Some(bytes)),
            Ok(StreamEvent::Error(message)) => {
                self.closed = true;
                Err(anyhow!(message))
            }
            Ok(StreamEvent::Closed) | Err(mpsc::TryRecvError::Disconnected) => {
                self.closed = true;
                Ok(None)
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
        }
    }

    pub fn read_timeout(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        match self.events.recv_timeout(timeout) {
            Ok(StreamEvent::Data(bytes)) => Ok(Some(bytes)),
            Ok(StreamEvent::Error(message)) => {
                self.closed = true;
                Err(anyhow!(message))
            }
            Ok(StreamEvent::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.closed = true;
                Ok(None)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                bail!("daemon stream timed out")
            }
        }
    }

    pub fn write(&self, bytes: &[u8]) -> Result<()> {
        self.write_data(bytes, false)
    }

    fn write_data(&self, bytes: &[u8], compress: bool) -> Result<()> {
        if self.is_closed() {
            bail!("daemon terminal stream is closed");
        }
        self.state
            .writer
            .send(Frame::data(self.stream_id, 0, bytes, compress))
    }

    pub fn is_closed(&self) -> bool {
        self.closed || !self.state.alive.load(Ordering::Acquire)
    }
}

impl Drop for BridgeStream {
    fn drop(&mut self) {
        self.state
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.stream_id);
        let frame = Frame::new(FrameKind::CloseStream, self.stream_id, 0, vec![]);
        let _ = self.state.writer.send(frame);
    }
}

impl ConnectionState {
    fn fail_all(&self, message: impl Into<String>) {
        self.alive.store(false, Ordering::Release);
        let message = message.into();
        let pending = std::mem::take(
            &mut *self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for (_, request) in pending {
            let _ = request
                .sender
                .send(Err(RequestError::Transport(message.clone())));
        }
        let streams = std::mem::take(
            &mut *self
                .streams
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for (_, stream) in streams {
            let _ = stream.send(StreamEvent::Closed);
        }
    }

    fn shutdown(&self) {
        self.fail_all("bridge connection closed");
        self.writer.close();
        if let Some(mut child) = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub struct BridgeConnection {
    state: Arc<ConnectionState>,
}

impl BridgeConnection {
    pub fn connect_ssh(
        alias: &str,
        options: &BridgeOptions,
    ) -> Result<(Arc<Self>, Option<String>)> {
        Self::connect_ssh_with_progress(alias, options, |_| {})
    }

    pub fn connect_ssh_with_progress(
        alias: &str,
        options: &BridgeOptions,
        mut progress: impl FnMut(TaskProgress),
    ) -> Result<(Arc<Self>, Option<String>)> {
        progress(TaskProgress::pending(format!("Connecting to {alias}")));
        let mut command = Command::new("ssh");
        command.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "RequestTTY=no",
            "-o",
            "IPQoS=lowdelay",
            "-o",
            &format!("ConnectTimeout={}", options.connect_timeout_secs),
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ConnectionAttempts=3",
        ]);
        if !options.reverse_tunnel.trim().is_empty() {
            command.args([
                "-o",
                "ExitOnForwardFailure=yes",
                "-R",
                options.reverse_tunnel.trim(),
            ]);
        }
        let bootstrap = remote_bootstrap_script(&options.command, &options.remote_environment);
        command
            .arg(alias)
            .arg(format!("sh -c {}", shell_quote(&bootstrap)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| format!("failed to open muxloomd bridge to {alias}"))?;
        let mut writer = child.stdin.take().context("ssh bridge has no stdin")?;
        let reader = BufReader::new(child.stdout.take().context("ssh bridge has no stdout")?);
        let stderr_lines = child
            .stderr
            .take()
            .map(|stderr| capture_bridge_stderr(stderr, alias));
        progress(TaskProgress::pending(format!("Checking {alias} companion")));
        let (provision_notice, reader) = match negotiate_remote_companion(
            alias,
            options,
            &mut child,
            reader,
            &mut writer,
            stderr_lines.as_ref(),
            &mut progress,
        ) {
            Ok(negotiated) => negotiated,
            Err(error) => {
                // Abandoning the bootstrap is what ends the deadline's reader
                // thread too: killing ssh closes the pipe it is parked on.
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        progress(TaskProgress::pending(format!("Starting {alias} companion")));
        let connection = Self::from_parts(alias.to_string(), reader, writer, Some(child));
        Ok((Self::handshake(connection, alias)?, provision_notice))
    }

    pub fn connect_local(configured_command: &str) -> Result<Arc<Self>> {
        // A test build never opens the machine's own daemon. The bridge is a
        // child process and the state directory reaches it through the
        // environment, so a test that sets none gets a companion pointed at
        // whatever the developer running the suite happens to have open: it
        // lists their real sessions, and until this was noticed it retired
        // their daemon and put an uncommitted debug build in its place, every
        // time `cargo test` ran. Every suite that means to drive a daemon
        // stands up a scratch root and says so; one that has not is asking for
        // the real one by accident, and is told no rather than answered.
        #[cfg(test)]
        if std::env::var_os("MUXLOOMD_STATE_DIR").is_none() {
            bail!(
                "a test asked for the local companion without a scratch \
                 MUXLOOMD_STATE_DIR, and a test build will not reach the \
                 machine's own daemon to answer it"
            );
        }
        let executable = if configured_command == "muxloomd" {
            local_companion()
                .map_err(|places| anyhow!(no_local_companion(&places)))?
                .to_string_lossy()
                .into_owned()
        } else {
            configured_command.into()
        };
        let mut child = Command::new(&executable)
            .arg("bridge")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to open local muxloomd bridge via {executable}"))?;
        let writer = child.stdin.take().context("local bridge has no stdin")?;
        let reader = child.stdout.take().context("local bridge has no stdout")?;
        let complaints = Arc::new(Mutex::new(Vec::<String>::new()));
        if let Some(stderr) = child.stderr.take() {
            let collected = Arc::clone(&complaints);
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    debug::log("bridge", format!("target=local daemon: {line}"));
                    let mut collected = collected
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if collected.len() == LOCAL_BRIDGE_COMPLAINTS {
                        collected.remove(0);
                    }
                    collected.push(line);
                }
            });
        }
        let connection = Self::from_parts("local".into(), reader, writer, Some(child));
        Self::handshake(connection, "local").map_err(|error| {
            // A bridge that cannot reach the daemon says why on stderr and
            // exits, which the handshake only sees as a closed pipe. Give the
            // caller the explanation instead of the symptom.
            thread::sleep(LOCAL_BRIDGE_COMPLAINT_GRACE);
            let said = complaints
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .join("; ");
            if said.is_empty() {
                error
            } else {
                error.context(format!("the local muxloomd bridge reported: {said}"))
            }
        })
    }

    fn handshake(connection: Arc<Self>, target: &str) -> Result<Arc<Self>> {
        match connection.request(DaemonRequest::Hello {
            client_version: env!("CARGO_PKG_VERSION").into(),
            protocol_version: PROTOCOL_VERSION,
            capabilities: vec![crate::daemon_protocol::JSON_LZ4_CAPABILITY.into()],
        })? {
            BridgeReply {
                response:
                    DaemonResponse::Hello {
                        protocol_version,
                        capabilities,
                        daemon_version,
                        daemon_generation,
                        ..
                    },
                ..
            } if protocol_version == PROTOCOL_VERSION => {
                *connection
                    .state
                    .capabilities
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    capabilities.into_iter().collect();
                *connection
                    .state
                    .daemon_version
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(daemon_version);
                *connection
                    .state
                    .daemon_generation
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(daemon_generation);
                debug::log(
                    "bridge",
                    format!("connected target={target} via one persistent bridge"),
                );
                Ok(connection)
            }
            reply => {
                connection.state.shutdown();
                bail!(
                    "invalid muxloomd handshake from {target}: {:?}",
                    reply.response
                )
            }
        }
    }

    fn from_parts(
        target: String,
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        child: Option<Child>,
    ) -> Arc<Self> {
        let frames = Arc::new(FrameWriter::default());
        let state = Arc::new(ConnectionState {
            target,
            writer: Arc::clone(&frames),
            child: Mutex::new(child),
            pending: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            next_request: AtomicU64::new(1),
            next_stream: AtomicU64::new(u64::from(stream::PTY_BASE)),
            alive: AtomicBool::new(true),
            capabilities: Mutex::new(HashSet::new()),
            daemon_version: Mutex::new(None),
            daemon_generation: Mutex::new(None),
            smoothed_rtt_ms: AtomicU64::new(0),
        });
        spawn_writer(frames, Arc::downgrade(&state), writer);
        spawn_reader(Arc::clone(&state), reader);
        spawn_heartbeat(Arc::downgrade(&state));
        Arc::new(Self { state })
    }

    fn request(&self, request: DaemonRequest) -> Result<BridgeReply> {
        if !self.state.alive.load(Ordering::Acquire) {
            bail!("muxloomd bridge to {} is closed", self.state.target);
        }
        let high_priority = is_interactive_request(&request);
        let measure_rtt = request_measures_rtt(&request);
        let compress_json = !matches!(request, DaemonRequest::Hello { .. })
            && self.has_capability(crate::daemon_protocol::JSON_LZ4_CAPABILITY);
        let request_id = self.state.next_request.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        self.state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                request_id,
                PendingRequest {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    data: Vec::new(),
                    sender,
                },
            );
        let started = Instant::now();
        let frame = Frame::json_with_compression(
            FrameKind::Request,
            0,
            request_id,
            &request,
            compress_json,
        )?;
        if let Err(error) = self.state.writer.send_priority(frame, high_priority) {
            self.state
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&request_id);
            self.state.fail_all(error.to_string());
            return Err(error);
        }
        match receiver.recv_timeout(REQUEST_TIMEOUT) {
            Ok(Ok(reply)) => {
                if measure_rtt {
                    let sample = (started.elapsed().as_millis() as u64).max(1);
                    let prev = self.state.smoothed_rtt_ms.load(Ordering::Relaxed);
                    let next = if prev == 0 {
                        sample
                    } else {
                        ((prev * 7) + sample) / 8
                    };
                    self.state
                        .smoothed_rtt_ms
                        .store(next.max(1), Ordering::Relaxed);
                }
                Ok(reply)
            }
            Ok(Err(RequestError::Daemon(message))) => {
                Err(anyhow::Error::new(DaemonRefusal(message)))
            }
            Ok(Err(RequestError::Transport(message))) => Err(anyhow!(message)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.state
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&request_id);
                bail!("muxloomd request {request_id} timed out")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("muxloomd request {request_id} was disconnected")
            }
        }
    }

    fn write_frame(&self, frame: Frame) -> Result<()> {
        self.state.writer.send(frame)
    }

    pub fn run_shell(&self, script: &str, environment: &[(String, String)]) -> Result<Output> {
        let reply = self.request(DaemonRequest::RunShell {
            script: script.into(),
            environment: environment.to_vec(),
        })?;
        match reply.response {
            DaemonResponse::ShellComplete { exit_code } => Ok(Output {
                status: exit_status(exit_code),
                stdout: reply.stdout,
                stderr: reply.stderr,
            }),
            DaemonResponse::Error { message } => bail!("muxloomd shell failed: {message}"),
            response => bail!("unexpected muxloomd shell response: {response:?}"),
        }
    }

    pub fn list_sessions(&self) -> Result<Vec<DaemonSession>> {
        self.sessions(false, None)
    }

    /// Only what the daemon is running: the archive it loaded at startup is
    /// left out. This is what to ask on a repeating round — see
    /// [`DaemonRequest::ListSessions`] for what it saves.
    pub fn list_live_sessions(&self) -> Result<Vec<DaemonSession>> {
        self.sessions(true, None)
    }

    /// One running session, by id, for a round that is about one session.
    ///
    /// A daemon too old to read the id answers with all of them, so the find is
    /// here rather than assumed away: what comes back is the session asked for
    /// either way, and only what it cost to say so differs.
    pub fn live_session(&self, session_id: &str) -> Result<Option<DaemonSession>> {
        Ok(self
            .sessions(true, Some(session_id.to_string()))?
            .into_iter()
            .find(|session| session.id == session_id))
    }

    /// One session by name, running or filed.
    ///
    /// For the questions an archived session still answers - what it was, and
    /// whether it ended - where reaching for the list to answer them carries
    /// every conversation the machine has ever held.
    pub fn known_session(&self, session_id: &str) -> Result<Option<DaemonSession>> {
        Ok(self
            .sessions(false, Some(session_id.to_string()))?
            .into_iter()
            .find(|session| session.id == session_id))
    }

    /// Who begat whom on this machine, for a round that only weighs whether one
    /// session may write into another.
    ///
    /// A daemon too old to answer is asked the expensive way and read down to
    /// the same two fields, because a lineage that came back empty is not the
    /// same as one with no links in it: the check reads a missing chain as
    /// "somebody else's session" and refuses.
    pub fn lineage(&self) -> Result<Vec<(String, Option<String>)>> {
        if !self.has_capability(LINEAGE_CAPABILITY) {
            return Ok(self
                .list_sessions()?
                .into_iter()
                .map(|session| (session.id, session.parent))
                .collect());
        }
        match self.request(DaemonRequest::Lineage)?.response {
            DaemonResponse::Parents { parents } => Ok(parents),
            response => bail!("unexpected lineage response: {response:?}"),
        }
    }

    fn sessions(&self, live_only: bool, only: Option<String>) -> Result<Vec<DaemonSession>> {
        match self
            .request(DaemonRequest::ListSessions { live_only, only })?
            .response
        {
            DaemonResponse::Sessions { sessions } => Ok(sessions),
            response => bail!("unexpected session-list response: {response:?}"),
        }
    }

    pub fn daemon_status(&self) -> Result<(u32, usize)> {
        match self.request(DaemonRequest::Status)?.response {
            DaemonResponse::Status { pid, clients, .. } => Ok((pid, clients)),
            response => bail!("unexpected status response: {response:?}"),
        }
    }

    pub fn read_history(
        &self,
        session_id: String,
        offset_from_bottom: usize,
        lines: usize,
        rendered: bool,
    ) -> Result<BridgeHistory> {
        self.read_history_from(session_id, offset_from_bottom, lines, rendered, false)
    }

    /// [`Self::read_history`], with rows counted from the last drawn row when
    /// `from_drawn` is set — see [`DaemonRequest::ReadHistory`].
    pub fn read_history_from(
        &self,
        session_id: String,
        offset_from_bottom: usize,
        lines: usize,
        rendered: bool,
        from_drawn: bool,
    ) -> Result<BridgeHistory> {
        let reply = self.request(DaemonRequest::ReadHistory {
            session_id,
            offset_from_bottom,
            lines,
            rendered,
            from_drawn,
        })?;
        match reply.response {
            DaemonResponse::HistoryComplete {
                total_lines,
                columns,
                rows,
                offset_from_bottom,
                rendered,
                reached_start,
                alternate_screen,
            } => Ok(BridgeHistory {
                bytes: reply.data,
                total_lines,
                columns,
                rows,
                offset_from_bottom,
                rendered,
                reached_start,
                alternate_screen,
            }),
            response => bail!("unexpected history response: {response:?}"),
        }
    }

    pub fn search_history(
        &self,
        session_id: String,
        query: String,
        max_matches: usize,
    ) -> Result<Vec<DaemonHistoryMatch>> {
        match self
            .request(DaemonRequest::SearchHistory {
                session_id,
                query,
                max_matches,
            })?
            .response
        {
            DaemonResponse::HistoryMatches { matches } => Ok(matches),
            response => bail!("unexpected history-search response: {response:?}"),
        }
    }

    /// The machine's captures searched for the same word in one round: the
    /// recently written ones, or every one of them when `deep`.
    ///
    /// Answers with what it read and what it passed over, so that a near search
    /// coming back empty can say so rather than looking like a machine that
    /// never heard the word.
    ///
    /// A daemon too old to answer is walked session by session the way it
    /// always was, so an old daemon still answers a search - every capture, and
    /// slowly, which is what it did before this existed.
    pub fn search_history_all(
        &self,
        query: &str,
        max_matches: usize,
        deep: bool,
    ) -> Result<(Vec<DaemonHistorySearchHit>, usize, usize)> {
        if !self.has_capability(HISTORY_SEARCH_CAPABILITY) {
            let mut hits = Vec::new();
            let mut searched = 0usize;
            for session in self
                .list_sessions()?
                .into_iter()
                .filter(|session| !session.temporary)
            {
                searched += 1;
                // A session that will not answer is left out rather than
                // failing the round: it may have been put down between the
                // list and the question.
                let Ok(matches) =
                    self.search_history(session.id.clone(), query.into(), max_matches)
                else {
                    continue;
                };
                if matches.is_empty() {
                    continue;
                }
                hits.push(DaemonHistorySearchHit {
                    session_id: session.id,
                    label: session.label,
                    matches,
                });
            }
            // Nothing skipped: a daemon this old has no pool to stop at, so it
            // read everything whether or not that was asked for.
            return Ok((hits, searched, 0));
        }
        match self
            .request(DaemonRequest::SearchHistoryAll {
                query: query.into(),
                max_matches,
                deep,
            })?
            .response
        {
            DaemonResponse::HistorySearch {
                hits,
                searched,
                skipped,
            } => Ok((hits, searched, skipped)),
            response => bail!("unexpected history-search response: {response:?}"),
        }
    }

    /// The conversations `kind` has held in `path`, read by the daemon off the
    /// runtime's own transcripts. `None` from a daemon too old to read them.
    pub fn list_threads(
        &self,
        kind: AgentKind,
        path: String,
        limit: usize,
    ) -> Result<Option<Vec<crate::daemon_protocol::DaemonThread>>> {
        if !self.has_capability(crate::daemon_protocol::THREADS_CAPABILITY) {
            return Ok(None);
        }
        if kind == AgentKind::OpenCode
            && !self.has_capability(crate::daemon_protocol::OPENCODE_THREADS_CAPABILITY)
        {
            return Ok(None);
        }
        match self
            .request(DaemonRequest::ListThreads {
                kind: kind.as_str().into(),
                path,
                limit,
            })?
            .response
        {
            DaemonResponse::Threads { threads } => Ok(Some(threads)),
            response => bail!("unexpected thread-list response: {response:?}"),
        }
    }

    pub fn list_directory(&self, path: String) -> Result<DirectoryListing> {
        match self
            .request(DaemonRequest::ListDirectory { path })?
            .response
        {
            DaemonResponse::Directory { listing } => Ok(listing),
            response => bail!("unexpected directory-list response: {response:?}"),
        }
    }

    pub fn list_files(&self, path: String) -> Result<FileListing> {
        match self.request(DaemonRequest::ListFiles { path })?.response {
            DaemonResponse::Files { listing } => Ok(listing),
            response => bail!("unexpected file-list response: {response:?}"),
        }
    }

    pub fn preview_file(&self, path: String, limit: usize) -> Result<FilePreview> {
        match self
            .request(DaemonRequest::PreviewFile { path, limit })?
            .response
        {
            DaemonResponse::Preview { preview } => Ok(preview),
            response => bail!("unexpected file-preview response: {response:?}"),
        }
    }

    pub fn probe_executables(&self, executables: Vec<String>) -> Result<Vec<String>> {
        match self
            .request(DaemonRequest::ProbeExecutables { executables })?
            .response
        {
            DaemonResponse::Executables { available } => Ok(available),
            response => bail!("unexpected executable-probe response: {response:?}"),
        }
    }

    pub fn tcp_listener_ports(&self) -> Result<Vec<u16>> {
        self.require_capability("tcp-listeners-v1")?;
        match self.request(DaemonRequest::ListTcpListeners)?.response {
            DaemonResponse::TcpListeners { ports } => Ok(ports),
            response => bail!("unexpected TCP-listener response: {response:?}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn launch(
        &self,
        session_id: String,
        kind: String,
        path: String,
        label: String,
        temporary: bool,
        executable: String,
        args: Vec<String>,
        environment: Vec<(String, String)>,
        created_at: u64,
        parent: Option<String>,
        powers: Option<crate::model::Powers>,
        initial_prompt: Option<String>,
        first_prompt: Option<String>,
        profile: Option<String>,
    ) -> Result<DaemonSession> {
        if profile.is_some() {
            self.require_capability(crate::profiles::CAPABILITY)?;
        }
        match self
            .request(DaemonRequest::Launch {
                session_id,
                kind,
                path,
                label,
                temporary,
                executable,
                args,
                environment,
                created_at,
                columns: 120,
                rows: 40,
                parent,
                powers,
                initial_prompt,
                first_prompt,
                profile,
            })?
            .response
        {
            DaemonResponse::Launched { session } => Ok(*session),
            response => bail!("unexpected launch response: {response:?}"),
        }
    }

    pub fn archive(&self, session_id: String) -> Result<()> {
        self.expect_ack(DaemonRequest::Archive {
            session_id,
            keep_fleet: false,
        })
    }

    /// Put one session down and leave what it started running, because it is
    /// coming straight back on its own number.
    pub fn archive_alone(&self, session_id: String) -> Result<()> {
        self.require_capability(crate::profiles::CAPABILITY)?;
        self.expect_ack(DaemonRequest::Archive {
            session_id,
            keep_fleet: true,
        })
    }

    /// Ask for, or change, the machine's Agy profiles; every answer is the
    /// list as it stands afterwards.
    pub fn profiles(
        &self,
        mut request: DaemonRequest,
    ) -> Result<Vec<crate::profiles::ProfileInfo>> {
        self.require_capability(crate::profiles::CAPABILITY)?;
        if matches!(request, DaemonRequest::RenameProfile { .. }) {
            self.require_capability(crate::profiles::RENAME_CAPABILITY)?;
        }
        if let DaemonRequest::ListProfiles { refresh } = &mut request
            && *refresh
            && !self.has_capability(crate::profiles::USAGE_REFRESH_CAPABILITY)
        {
            *refresh = false;
        }
        match self.request(request)?.response {
            DaemonResponse::Profiles { profiles } => Ok(profiles),
            response => bail!("unexpected profile response: {response:?}"),
        }
    }

    pub fn set_session_profile_auto(&self, session_id: String, profile_auto: bool) -> Result<()> {
        self.require_capability(crate::profiles::AUTO_SUBAGENTS_CAPABILITY)?;
        self.expect_ack(DaemonRequest::SetSessionProfileAuto {
            session_id,
            profile_auto,
        })
    }

    /// Name a session on its own record, which is the one every reader of it
    /// asks: other dashboards, chat cards, and the session's own signature.
    pub fn set_label(&self, session_id: String, label: String) -> Result<()> {
        self.set_label_with_role(session_id, label, None)
    }

    pub fn set_label_with_role(
        &self,
        session_id: String,
        label: String,
        role: Option<String>,
    ) -> Result<()> {
        self.expect_ack(DaemonRequest::SetLabel {
            session_id,
            label,
            role,
        })
    }

    pub fn send_input(&self, session_id: String, bytes: Vec<u8>) -> Result<()> {
        self.require_capability("send-input-v1")?;
        self.expect_ack(DaemonRequest::SendInput { session_id, bytes })
    }

    pub fn set_trigger(&self, trigger: Trigger) -> Result<Trigger> {
        self.require_capability(TRIGGERS_CAPABILITY)?;
        match self
            .request(DaemonRequest::SetTrigger { trigger })?
            .response
        {
            DaemonResponse::Triggers { triggers } => triggers
                .into_iter()
                .next()
                .context("muxloomd stored the trigger but did not report it back"),
            response => bail!("unexpected trigger response: {response:?}"),
        }
    }

    pub fn list_triggers(&self, session_id: Option<String>) -> Result<Vec<Trigger>> {
        self.require_capability(TRIGGERS_CAPABILITY)?;
        match self
            .request(DaemonRequest::ListTriggers { session_id })?
            .response
        {
            DaemonResponse::Triggers { triggers } => Ok(triggers),
            response => bail!("unexpected trigger response: {response:?}"),
        }
    }

    pub fn delete_trigger(&self, id: String) -> Result<()> {
        self.require_capability(TRIGGERS_CAPABILITY)?;
        self.expect_ack(DaemonRequest::DeleteTrigger { id })
    }

    pub fn talk_post(&self, draft: TalkDraft) -> Result<TalkMessage> {
        self.require_capability(TALK_CAPABILITY)?;
        match self.request(DaemonRequest::TalkPost { draft })?.response {
            DaemonResponse::Talk { page } => page
                .messages
                .into_iter()
                .next()
                .context("muxloomd filed the message but did not report it back"),
            response => bail!("unexpected talk response: {response:?}"),
        }
    }

    pub fn talk_read(&self, filter: TalkFilter) -> Result<TalkPage> {
        self.require_capability(TALK_CAPABILITY)?;
        match self.request(DaemonRequest::TalkRead { filter })?.response {
            DaemonResponse::Talk { page } => Ok(page),
            response => bail!("unexpected talk response: {response:?}"),
        }
    }

    /// Empty this machine's board, keeping the marks that say how far it got.
    pub fn talk_clear(&self) -> Result<usize> {
        self.require_capability(TALK_CAPABILITY)?;
        match self.request(DaemonRequest::TalkClear)?.response {
            DaemonResponse::TalkCleared { dropped } => Ok(dropped),
            response => bail!("unexpected talk response: {response:?}"),
        }
    }

    /// What the board on this machine holds, telling it the name a human uses
    /// for the machine while we are here: the controller is the only thing
    /// that knows it, and a message carries it for reading later.
    pub fn talk_status(&self, label: Option<String>) -> Result<TalkState> {
        self.require_capability(TALK_CAPABILITY)?;
        match self.request(DaemonRequest::TalkStatus { label })?.response {
            DaemonResponse::TalkBoard { state } => Ok(state),
            response => bail!("unexpected talk response: {response:?}"),
        }
    }

    pub fn talk_fetch(&self, from: TalkVector, limit: usize) -> Result<TalkBatch> {
        self.require_capability(TALK_CAPABILITY)?;
        match self
            .request(DaemonRequest::TalkFetch { from, limit })?
            .response
        {
            DaemonResponse::TalkCarry {
                messages,
                low_water,
                ..
            } => Ok(TalkBatch {
                messages,
                low_water,
            }),
            response => bail!("unexpected talk response: {response:?}"),
        }
    }

    /// Hand a batch to the board this connection speaks to, naming the board
    /// it came from. The sender travels for compatibility and diagnosis; the
    /// floors inside the batch are owner floors, and the receiving daemon
    /// adopts them without checking the sender, because a hub relaying a floor
    /// it learned from the origin names itself, not the origin.
    pub fn talk_append(&self, batch: TalkBatch, sender: &str) -> Result<usize> {
        self.require_capability(TALK_CAPABILITY)?;
        match self
            .request(DaemonRequest::TalkAppend {
                messages: batch.messages,
                low_water: batch.low_water,
                sender: sender.to_string(),
            })?
            .response
        {
            DaemonResponse::TalkCarry { added, .. } => Ok(added),
            response => bail!("unexpected talk response: {response:?}"),
        }
    }

    /// Hand a direct message to the machine the target session lives on. That
    /// daemon renders the envelope and decides whether the session is free
    /// enough to be typed into; what comes back is the message as it was
    /// filed, and what became of it.
    pub fn talk_deliver(
        &self,
        draft: TalkDraft,
        deliver: TalkDeliver,
        reply_expected: bool,
    ) -> Result<(TalkMessage, String, Option<String>)> {
        self.talk_deliver_with_submit(draft, deliver, reply_expected, true)
    }

    pub fn talk_deliver_with_submit(
        &self,
        draft: TalkDraft,
        deliver: TalkDeliver,
        reply_expected: bool,
        submit: bool,
    ) -> Result<(TalkMessage, String, Option<String>)> {
        self.require_capability(DIRECT_CAPABILITY)?;
        match self
            .request(DaemonRequest::TalkDeliver {
                draft,
                deliver,
                reply_expected,
                submit,
            })?
            .response
        {
            DaemonResponse::TalkDelivery {
                message,
                delivery,
                reason,
            } => Ok((*message, delivery, reason)),
            response => bail!("unexpected talk response: {response:?}"),
        }
    }

    /// Take whatever work this machine's agents have left for a controller,
    /// and whatever it has heard about where else a call can go. A daemon too
    /// old to have a relay simply has no work: an agent there never had a way
    /// to ask for any.
    pub fn relay_poll(
        &self,
        peers: Vec<RelayPeer>,
        via: &str,
        who: &str,
    ) -> Result<(Vec<RelayJob>, Vec<RelayPeer>)> {
        if !self.has_capability(RELAY_CAPABILITY) {
            return Ok((Vec::new(), Vec::new()));
        }
        match self
            .request(DaemonRequest::RelayPoll {
                peers,
                via: via.to_string(),
                who: who.to_string(),
            })?
            .response
        {
            DaemonResponse::RelayWork { jobs, known } => Ok((jobs, known)),
            response => bail!("unexpected relay response: {response:?}"),
        }
    }

    /// Hand back what a job produced, successfully or not.
    pub fn relay_complete(&self, id: String, ok: bool, output: String) -> Result<()> {
        self.expect_ack(DaemonRequest::RelayComplete { id, ok, output })
    }

    /// Leave an errand on this machine's queue for whichever controller can run
    /// it. A dashboard uses this the same way an agent does, and for the same
    /// reason: the machine it wants is one it has no route to, and this daemon
    /// is where the controller that does have one comes round.
    pub fn relay_submit(&self, tool: &str, arguments: &str, session: &str) -> Result<String> {
        self.require_capability(RELAY_CAPABILITY)?;
        match self
            .request(DaemonRequest::RelaySubmit {
                tool: tool.to_string(),
                arguments: arguments.to_string(),
                session: session.to_string(),
            })?
            .response
        {
            DaemonResponse::RelayTicket { id } => Ok(id),
            response => bail!("unexpected relay response: {response:?}"),
        }
    }

    /// What came back for an errand, or that nothing has yet.
    pub fn relay_result(&self, id: &str) -> Result<RelayAnswer> {
        self.require_capability(RELAY_CAPABILITY)?;
        match self
            .request(DaemonRequest::RelayResult { id: id.to_string() })?
            .response
        {
            DaemonResponse::Relayed { answer } => Ok(answer),
            response => bail!("unexpected relay response: {response:?}"),
        }
    }

    /// What channel set this machine holds and what its agents have said to
    /// the human since this was last asked, or `None` from a daemon too old to
    /// hold either. The answer carries revision and shape, never a secret.
    pub fn channels_get(&self) -> Result<Option<(ChannelSet, Vec<ChannelReceipt>)>> {
        if !self.has_capability(CHANNELS_CAPABILITY) {
            return Ok(None);
        }
        match self.request(DaemonRequest::ChannelsGet)?.response {
            DaemonResponse::Channels { set, receipts } => Ok(Some((set, receipts))),
            response => bail!("unexpected channels response: {response:?}"),
        }
    }

    /// Leave a receipt here for whichever dashboard comes round next. A daemon
    /// too old to keep one simply does not, and the message still went out —
    /// the human's reply lands on the board instead of on the sender.
    pub fn channel_sent(&self, receipt: ChannelReceipt) -> Result<()> {
        if !self.has_capability(CHANNELS_CAPABILITY) {
            return Ok(());
        }
        self.expect_ack(DaemonRequest::ChannelSent { receipt })
    }

    /// Hand this machine the channels it may speak through.
    pub fn channels_put(&self, set: &ChannelSet) -> Result<()> {
        self.require_capability(CHANNELS_CAPABILITY)?;
        self.expect_ack(DaemonRequest::ChannelsPut { set: set.clone() })
    }

    /// Take the attention edges this daemon marked for parents but has not
    /// told anyone about, handing them over in the same breath. A daemon too
    /// old to watch has none, which is the same answer as a young one that
    /// saw nothing.
    pub fn drain_alerts(&self) -> Result<Vec<ParentAlert>> {
        if !self.has_capability(PARENT_ALERT_CAPABILITY) {
            return Ok(Vec::new());
        }
        match self.request(DaemonRequest::DrainAlerts)?.response {
            DaemonResponse::Alerts { alerts } => Ok(alerts),
            response => bail!("unexpected alerts response: {response:?}"),
        }
    }

    fn has_capability(&self, capability: &str) -> bool {
        self.state
            .capabilities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(capability)
    }

    pub fn delete(&self, session_id: String) -> Result<()> {
        self.expect_ack(DaemonRequest::Delete { session_id })
    }

    pub fn resize(&self, session_id: String, columns: u16, rows: u16) -> Result<()> {
        self.expect_ack(DaemonRequest::Resize {
            session_id,
            columns,
            rows,
        })
    }

    /// Resize without waiting for the acknowledgement. Attached terminals are
    /// resized from the render loop, so waiting a round trip there would stall
    /// every pane whenever the layout changes on a slow link. The daemon
    /// ignores nothing: only our own reply handling is skipped.
    fn resize_detached(&self, session_id: String, columns: u16, rows: u16) -> Result<()> {
        let request_id = self.state.next_request.fetch_add(1, Ordering::Relaxed);
        self.state.writer.send_priority(
            Frame::json(
                FrameKind::Request,
                0,
                request_id,
                &DaemonRequest::Resize {
                    session_id,
                    columns,
                    rows,
                },
            )?,
            true,
        )
    }

    fn expect_ack(&self, request: DaemonRequest) -> Result<()> {
        match self.request(request)?.response {
            DaemonResponse::Ack => Ok(()),
            response => bail!("unexpected daemon response: {response:?}"),
        }
    }

    pub fn open_pty(
        &self,
        session_id: String,
        columns: u16,
        rows: u16,
        scrollback_rows: usize,
    ) -> Result<BridgeStream> {
        self.open_stream(OpenStream::Pty {
            session_id,
            columns,
            rows,
            scrollback_rows,
        })
    }

    pub fn open_tcp(&self, host: String, port: u16) -> Result<BridgeStream> {
        self.require_capability("tcp-forward-v1")?;
        self.open_stream(OpenStream::Tcp { host, port })
    }

    fn require_capability(&self, capability: &str) -> Result<()> {
        if self
            .state
            .capabilities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(capability)
        {
            Ok(())
        } else {
            // Reached only when the companion binary itself predates the
            // capability: a current companion serves forwarding from the
            // bridge process even when the daemon it talks to is older.
            bail!(
                "the muxloomd companion on this machine predates {capability}; update it to this client's generation"
            )
        }
    }

    pub fn open_file(
        &self,
        path: String,
        offset: u64,
        length: Option<u64>,
        media: bool,
    ) -> Result<BridgeStream> {
        self.open_stream(if media {
            OpenStream::Media {
                path,
                offset,
                length,
            }
        } else {
            OpenStream::File {
                path,
                offset,
                length,
            }
        })
    }

    fn open_stream(&self, open: OpenStream) -> Result<BridgeStream> {
        let stream_id = u32::try_from(self.state.next_stream.fetch_add(1, Ordering::Relaxed))
            .context("daemon stream id space exhausted")?;
        let (sender, events) = mpsc::channel();
        self.state
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(stream_id, sender);
        let frame = Frame::json(FrameKind::OpenStream, stream_id, 0, &open)?;
        if let Err(error) = self.write_frame(frame) {
            self.state
                .streams
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&stream_id);
            return Err(error);
        }
        Ok(BridgeStream {
            state: Arc::clone(&self.state),
            stream_id,
            events,
            closed: false,
        })
    }

    pub fn upload_file(
        &self,
        local_path: &std::path::Path,
        remote_path: String,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<()> {
        let parent = std::path::Path::new(&remote_path)
            .parent()
            .context("remote upload path has no parent")?
            .to_string_lossy()
            .into_owned();
        let mut file = std::fs::File::open(local_path)
            .with_context(|| format!("failed to open {}", local_path.display()))?;
        let size = file.metadata()?.len();
        let stream = self.open_stream(OpenStream::Upload {
            path: remote_path,
            size,
        })?;
        let mut buffer = vec![0; crate::daemon_protocol::DATA_CHUNK_SIZE];
        let mut sent = 0u64;
        progress(0, size);
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            stream.write_data(&buffer[..read], true)?;
            sent = sent.saturating_add(read as u64);
            progress(sent, size);
        }
        drop(stream);
        self.list_files(parent)?;
        Ok(())
    }

    pub fn is_alive(&self) -> bool {
        self.state.alive.load(Ordering::Acquire)
    }
}

impl Drop for BridgeConnection {
    fn drop(&mut self) {
        self.state.shutdown();
    }
}

fn spawn_reader(state: Arc<ConnectionState>, mut reader: impl Read + Send + 'static) {
    thread::spawn(move || {
        let result = (|| -> Result<()> {
            while let Some(frame) = Frame::read_from(&mut reader)? {
                match frame.kind {
                    FrameKind::Data => {
                        let payload = frame.decoded_payload()?;
                        let consumed = u32::try_from(payload.len()).unwrap_or(u32::MAX);
                        if frame.request_id != 0
                            && let Some(request) = state
                                .pending
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .get_mut(&frame.request_id)
                        {
                            match frame.stream_id {
                                stream::STDOUT => request.stdout.extend(payload),
                                stream::STDERR => request.stderr.extend(payload),
                                _ => request.data.extend(payload),
                            }
                        } else if let Some(stream) = state
                            .streams
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .get(&frame.stream_id)
                        {
                            let _ = stream.send(StreamEvent::Data(payload));
                        }
                        if frame.request_id == 0 && consumed > 0 {
                            state
                                .writer
                                .send(Frame::window_update(frame.stream_id, consumed))?;
                        }
                    }
                    FrameKind::Error if frame.stream_id != 0 => {
                        let response = frame.decode_json::<DaemonResponse>()?;
                        let message = match response {
                            DaemonResponse::Error { message } => message,
                            response => format!("unexpected stream error: {response:?}"),
                        };
                        if let Some(stream) = state
                            .streams
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&frame.stream_id)
                        {
                            let _ = stream.send(StreamEvent::Error(message));
                        }
                    }
                    FrameKind::Response | FrameKind::Error => {
                        let response = frame.decode_json::<DaemonResponse>()?;
                        if let Some(request) = state
                            .pending
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&frame.request_id)
                        {
                            let result = match response {
                                DaemonResponse::Error { ref message } => {
                                    Err(RequestError::Daemon(message.clone()))
                                }
                                _ => Ok(BridgeReply {
                                    response,
                                    stdout: request.stdout,
                                    stderr: request.stderr,
                                    data: request.data,
                                }),
                            };
                            let _ = request.sender.send(result);
                        }
                    }
                    FrameKind::Heartbeat => {}
                    FrameKind::CloseStream => {
                        if let Some(stream) = state
                            .streams
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&frame.stream_id)
                        {
                            let _ = stream.send(StreamEvent::Closed);
                        }
                    }
                    FrameKind::OpenStream | FrameKind::WindowUpdate | FrameKind::Request => {}
                }
            }
            bail!("bridge reached EOF")
        })();
        let message = result
            .err()
            .map_or_else(|| "bridge reader stopped".into(), |error| error.to_string());
        debug::log("bridge", format!("target={} {message}", state.target));
        state.fail_all(message);
    });
}

fn spawn_heartbeat(state: Weak<ConnectionState>) {
    thread::spawn(move || {
        loop {
            thread::sleep(HEARTBEAT_INTERVAL);
            let Some(state) = state.upgrade() else {
                return;
            };
            if !state.alive.load(Ordering::Acquire) {
                return;
            }
            let heartbeat = Frame::new(FrameKind::Heartbeat, 0, 0, vec![]);
            if let Err(error) = state.writer.send(heartbeat) {
                state.fail_all(error.to_string());
                return;
            }
        }
    });
}

/// Every place a `muxloomd` for this controller may be, in the order it is
/// looked for. Pure, so the search can be described without running it.
///
/// The layouts, in the order a running controller is most likely to have come
/// out of one: beside the controller, which is how an installed pair sits and
/// how a cargo profile directory holds both; one level up, which is the
/// bundle layouts; the sibling profile of the same cargo `target`, because a
/// controller built in debug and a companion built in release are still the
/// same tree; the two roots muxloom installs a companion into, which is the
/// same list the remote side already looks through
/// (`Runtime::register_target_agents`); and last the daemon's own stash, which
/// is a companion this machine is guaranteed to have whenever a daemon has run
/// here at all. `PATH` is asked after all of them and separately — it is the
/// only entry that is not a path we can name in advance.
fn local_companion_places(
    current_exe: Option<&Path>,
    home: Option<&Path>,
    data_home: Option<&Path>,
    stash: Option<&Path>,
) -> Vec<PathBuf> {
    let name = companion_name();
    let mut places: Vec<PathBuf> = Vec::new();
    let mut remember = |directory: PathBuf| {
        let candidate = directory.join(&name);
        if !places.contains(&candidate) {
            places.push(candidate);
        }
    };
    if let Some(directory) = current_exe.and_then(Path::parent) {
        remember(directory.to_path_buf());
        if let Some(up) = directory.parent() {
            remember(up.to_path_buf());
        }
        // A cargo tree: `target/<profile>` and `target/<triple>/<profile>` both
        // hang off a directory called `target`, and the profile beside the one
        // this controller was built in is the companion a person most often
        // has lying about.
        if let Some(target) = directory
            .ancestors()
            .find(|ancestor| ancestor.file_name() == Some(std::ffi::OsStr::new("target")))
        {
            for profile in ["debug", "release"] {
                remember(target.join(profile));
            }
        }
    }
    let data_home = data_home
        .map(Path::to_path_buf)
        .or_else(|| home.map(|home| home.join(".local/share")));
    if let Some(data_home) = data_home {
        remember(data_home.join("muxloom/bin"));
    }
    if let Some(home) = home {
        remember(home.join(".local/bin"));
    }
    if let Some(stash) = stash {
        remember(stash.to_path_buf());
    }
    places
}

/// The daemon's stashed copy of itself, which is never called `muxloomd`.
///
/// A serving daemon copies its own executable into `<state>/muxloom/bin` so a
/// package manager cannot take that file away from its keepers mid-life, and
/// names the copy after the generation it is — `muxloomd-0-5-5-protocol-1-...`
/// — then sweeps every other name out of that directory (`stash_executable` in
/// `daemon.rs`). A machine whose only companion is that stash therefore has a
/// perfectly good `muxloomd` that the literal-name search cannot see, and the
/// sweep means a `muxloomd` symlink put there by hand is deleted the next time
/// a daemon starts.
///
/// Guessing at a versioned name is only safe here because of that sweep: the
/// directory holds exactly one file, and it is always a copy of a daemon that
/// ran on this machine. The same guess beside the executable would be
/// dangerous — a controller keeps `muxloomd-{triple}` cross-builds *for other
/// machines* there — which is why nothing else in this search does it. What is
/// found still has to survive `Bridge::handshake` like any other companion, so
/// a stale generation announces itself as one rather than being trusted for
/// its name.
fn stashed_companion(stash: &Path) -> Option<PathBuf> {
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(stash).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("muxloomd-") {
            continue;
        }
        let Ok(data) = entry.metadata() else { continue };
        if !data.is_file() {
            continue;
        }
        let at = data.modified().unwrap_or(std::time::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(seen, _)| at > *seen) {
            newest = Some((at, entry.path()));
        }
    }
    newest.map(|(_, path)| path)
}

fn companion_name() -> String {
    format!("muxloomd{}", env::consts::EXE_SUFFIX)
}

/// The companion this controller should run, or every place that was looked in
/// without finding one.
///
/// A controller that is built rather than installed used to fall off the end of
/// this search onto the bare name `muxloomd`, and a `PATH` without one turned
/// that into an `ENOENT` naming nothing anybody could act on — while every
/// session call on this machine goes through the bridge, so the machine simply
/// stopped existing to the fleet. Ending in a list of places is what makes the
/// failure answerable.
fn local_companion_in(
    places: Vec<PathBuf>,
    path_var: Option<&std::ffi::OsStr>,
    stash: Option<&Path>,
) -> Result<PathBuf, Vec<PathBuf>> {
    if let Some(found) = places.iter().find(|candidate| candidate.is_file()) {
        return Ok(found.clone());
    }
    // `PATH` next, and resolved to the path it was found at rather than left as
    // a bare name: the difference is whether the next error can say where it
    // looked.
    let name = companion_name();
    let found = path_var.and_then(|path| {
        env::split_paths(path)
            .map(|directory| directory.join(&name))
            .find(|candidate| candidate.is_file())
    });
    // And last the daemon's stash, where the companion is real but is not
    // called `muxloomd`. Last because it is the only entry found by shape
    // rather than by name: anything installed deliberately outranks it. The
    // directory is passed in rather than taken off the end of `places`, so a
    // build with no stash cannot fall through to guessing at versioned names
    // in `~/.local/bin`, where they mean something else entirely.
    let found = found.or_else(|| stash.and_then(stashed_companion));
    found.ok_or(places)
}

/// The search, run against this process's own environment.
fn local_companion() -> Result<PathBuf, Vec<PathBuf>> {
    let exe = env::current_exe().ok();
    let home = crate::config::real_home_dir_option();
    let data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let stash = daemon_stash();
    let places = local_companion_places(
        exe.as_deref(),
        home.as_deref(),
        data_home.as_deref(),
        stash.as_deref(),
    );
    local_companion_in(places, env::var_os("PATH").as_deref(), stash.as_deref())
}

/// Where a serving daemon on this machine keeps the copy of itself, read the
/// way the daemon reads it (`DaemonPaths::discover`): `MUXLOOMD_STATE_DIR` is
/// the whole state directory, `XDG_STATE_HOME` is a root to hang `muxloom` off,
/// and neither means `~/.local/state/muxloom`.
fn daemon_stash() -> Option<PathBuf> {
    let root = match env::var_os("MUXLOOMD_STATE_DIR") {
        Some(state) => PathBuf::from(state),
        None => match env::var_os("XDG_STATE_HOME") {
            Some(state_home) => PathBuf::from(state_home).join("muxloom"),
            None => crate::config::real_home_dir_option()?.join(".local/state/muxloom"),
        },
    };
    Some(root.join("bin"))
}

/// What a controller with no companion says, naming every place it looked.
fn no_local_companion(places: &[PathBuf]) -> String {
    let looked = places
        .iter()
        .map(|place| place.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "this machine has no muxloomd to run its sessions. Looked in {looked}, and on PATH. \
         Everything about a session — listing, launching, typing, reading a screen — goes \
         through it, so until one is there this machine is unreachable to the fleet. A \
         controller built from the workspace wants `cargo build --bin muxloomd`, which puts \
         one beside it; an installed one wants muxloom installed whole, which puts both in \
         the same place."
    )
}

const BOOTSTRAP_MARKER: &str = "__MUXLOOM_BOOTSTRAP__";

/// The environment a target reaches the release through, as `export` lines for
/// the bootstrap's pull step. This is the host's own configuration, unmapped:
/// a proxy the operator pointed at `127.0.0.1:<port>` is the reverse tunnel
/// this very connection opened, and from the target that address is correct.
fn environment_prelude(environment: &[(String, String)]) -> String {
    let mut script = String::new();
    for (name, value) in environment {
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            continue;
        }
        script.push_str("        export ");
        script.push_str(name);
        script.push('=');
        script.push_str(&shell_quote(value));
        script.push('\n');
    }
    script
}

fn remote_bootstrap_script(
    configured_command: &str,
    pull_environment: &[(String, String)],
) -> String {
    format!(
        r#"configured={configured}
case "$configured" in "~/"*) configured="$HOME/${{configured#~/}}" ;; esac
install_root="${{XDG_DATA_HOME:-$HOME/.local/share}}/muxloom/bin"
installed="$install_root/muxloomd"
expected_protocol='{protocol_version}'
os=$(uname -s 2>/dev/null || printf unknown)
arch=$(uname -m 2>/dev/null || printf unknown)
candidate=
if [ -x "$installed" ] && [ "$("$installed" protocol-version 2>/dev/null || true)" = "$expected_protocol" ]; then
    candidate="$installed"
elif command -v "$configured" >/dev/null 2>&1 && [ "$("$configured" protocol-version 2>/dev/null || true)" = "$expected_protocol" ]; then
    candidate="$configured"
elif [ -x "$configured" ] && [ "$("$configured" protocol-version 2>/dev/null || true)" = "$expected_protocol" ]; then
    candidate="$configured"
fi
if [ -n "$candidate" ]; then
    fingerprint=$("$candidate" binary-sha256 2>/dev/null || true)
    case "$fingerprint" in ''|*[!0-9a-fA-F]*) fingerprint=legacy ;; esac
    version=$("$candidate" --version 2>/dev/null || true)
    version=${{version##* }}
    case "$version" in ''|*[!0-9A-Za-z.+-]*) version=unknown ;; esac
    generation=$("$candidate" generation 2>/dev/null || true)
    case "$generation" in ''|*[!0-9A-Za-z.:@+_-]*) generation=unknown ;; esac
    printf '{marker} HAVE %s %s %s %s %s\n' "$os" "$arch" "$fingerprint" "$version" "$generation"
else
    printf '{marker} NEED %s %s\n' "$os" "$arch"
fi
# The controller answers with one action at a time. A pull that comes back
# empty-handed is reported and the loop waits for the next one, so a machine
# that cannot reach the release still gets the bytes pushed down this pipe.
while IFS= read -r muxloom_action; do
case "$muxloom_action" in
    USE)
        if [ -n "$candidate" ]; then
            exec "$candidate" bridge
        fi
        printf 'invalid bootstrap action\n' >&2
        exit 64 ;;
    'PULL '*)
        muxloom_rest=${{muxloom_action#PULL }}
        muxloom_url=${{muxloom_rest%% *}}
        muxloom_sum=${{muxloom_rest##* }}
        muxloom_failure=
        mkdir -p "$install_root"
        temporary="$installed.pull.$$"
        rm -f "$temporary"
        (
{pull_exports}        if command -v curl >/dev/null 2>&1; then
            curl -fsSL --connect-timeout 8 --max-time 120 --speed-limit 4096 --speed-time 20 -o "$temporary" "$muxloom_url"
        elif command -v wget >/dev/null 2>&1; then
            wget -q --timeout=20 --tries=1 -O "$temporary" "$muxloom_url"
        else
            exit 69
        fi
        ) >/dev/null 2>&1 || muxloom_failure='download failed'
        if [ -z "$muxloom_failure" ]; then
            if command -v sha256sum >/dev/null 2>&1; then
                muxloom_actual=$(sha256sum "$temporary" | cut -d' ' -f1)
            elif command -v shasum >/dev/null 2>&1; then
                muxloom_actual=$(shasum -a 256 "$temporary" | cut -d' ' -f1)
            elif command -v openssl >/dev/null 2>&1; then
                muxloom_actual=$(openssl dgst -sha256 "$temporary" | awk '{{print $NF}}')
            else
                muxloom_actual=
                muxloom_failure='no sha256 tool'
            fi
            if [ -z "$muxloom_failure" ] && [ "$muxloom_actual" != "$muxloom_sum" ]; then
                muxloom_failure='checksum mismatch'
            fi
        fi
        if [ -n "$muxloom_failure" ]; then
            rm -f "$temporary"
            printf '{marker} PULLFAILED %s\n' "$muxloom_failure"
            continue
        fi
        chmod 700 "$temporary"
        mv -f "$temporary" "$installed"
        printf '{marker} PULLED\n'
        exec "$installed" bridge ;;
    'INSTALL '*)
        muxloom_size=${{muxloom_action#INSTALL }}
        case "$muxloom_size" in ''|*[!0-9]*) printf 'invalid bootstrap size\n' >&2; exit 64 ;; esac
        mkdir -p "$install_root"
        temporary="$installed.tmp.$$"
        if head -c 0 </dev/null >/dev/null 2>&1; then
            head -c "$muxloom_size" > "$temporary"
        else
            dd bs=1 count="$muxloom_size" of="$temporary" 2>/dev/null
        fi
        chmod 700 "$temporary"
        mv -f "$temporary" "$installed"
        printf '{marker} INSTALLED\n'
        exec "$installed" bridge ;;
    *)
        printf 'invalid bootstrap action\n' >&2
        exit 64 ;;
esac
done
printf 'bootstrap stream closed before an action arrived\n' >&2
exit 64"#,
        configured = shell_quote(configured_command),
        protocol_version = PROTOCOL_VERSION,
        marker = BOOTSTRAP_MARKER,
        pull_exports = environment_prelude(pull_environment),
    )
}

fn capture_bridge_stderr(
    stderr: impl Read + Send + 'static,
    target: &str,
) -> Arc<Mutex<Vec<String>>> {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&lines);
    let target = target.to_string();
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            debug::log("bridge", format!("target={target} ssh: {line}"));
            captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(line);
        }
    });
    lines
}

/// Read one line of the bootstrap conversation, giving up after `timeout`.
///
/// A bare `read_line` on a pipe has no deadline of its own, and the reader is
/// generic enough that it cannot be polled portably. So the reader is moved
/// into a worker thread that sends it back with the line, and the wait happens
/// on a channel. On expiry the caller kills the ssh child, which closes the
/// pipe and lets the thread finish; the connection is being abandoned, so the
/// reader is not waited for.
///
/// `Ok(None)` is the stream closing before a newline. The error names the
/// machine, the phase that never answered and whatever the remote said on
/// stderr, so the person reading it knows which of the three reads failed.
fn read_bootstrap_line<R: BufRead + Send + 'static>(
    alias: &str,
    phase: &str,
    reader: R,
    timeout: Duration,
    stderr_lines: Option<&Arc<Mutex<Vec<String>>>>,
) -> Result<(Option<String>, R)> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = reader;
        let mut line = String::new();
        let read = reader.read_line(&mut line);
        let _ = sender.send((reader, read, line));
    });
    match receiver.recv_timeout(timeout) {
        Ok((reader, Ok(0), _)) => Ok((None, reader)),
        Ok((reader, Ok(_), line)) => Ok((Some(line), reader)),
        Ok((_, Err(error), _)) => {
            Err(error).with_context(|| format!("failed to read {phase} from {alias}"))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let said = stderr_lines
                .map(|lines| {
                    lines
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .join("; ")
                })
                .filter(|said| !said.is_empty());
            let detail = match said {
                Some(said) => format!("; the remote said: {said}"),
                None => String::new(),
            };
            bail!(
                "the bootstrap on {alias} gave no answer within {timeout:?} while waiting for \
                 {phase}{detail}"
            )
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            bail!("the bootstrap on {alias} ended while waiting for {phase}")
        }
    }
}

/// Wait for a bootstrap child to exit, killing it rather than waiting forever
/// once `timeout` has passed.
///
/// `Child::wait` has no deadline. A bootstrap that closes stdout and then
/// lingers hands the status read an EOF and leaves the connect thread — and
/// the per-target connect lock it holds — parked on a process that has already
/// said it will never report status. `Ok(true)` means the child exited on its
/// own; `Ok(false)` means the deadline passed and it was killed.
fn wait_for_bootstrap_child(child: &mut Child, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            return Ok(true);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        thread::sleep(remaining.min(BOOTSTRAP_REAP_INTERVAL));
    }
}

fn negotiate_remote_companion<R: BufRead + Send + 'static>(
    alias: &str,
    options: &BridgeOptions,
    child: &mut Child,
    reader: R,
    writer: &mut (impl Write + Send),
    stderr_lines: Option<&Arc<Mutex<Vec<String>>>>,
    progress: &mut impl FnMut(TaskProgress),
) -> Result<(Option<String>, R)> {
    let (status, reader) = read_bootstrap_line(
        alias,
        "its first status line",
        reader,
        BOOTSTRAP_TIMEOUT,
        stderr_lines,
    )?;
    let Some(status) = status else {
        let exited = wait_for_bootstrap_child(child, BOOTSTRAP_TIMEOUT)
            .with_context(|| format!("failed to wait for the muxloomd bootstrap on {alias}"))?;
        let said = stderr_lines
            .map(|lines| {
                lines
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .join("; ")
            })
            .filter(|detail| !detail.is_empty());
        let detail = match (said, exited) {
            (Some(said), true) => said,
            (Some(said), false) => format!(
                "{said}; the bootstrap closed its output but did not exit within {BOOTSTRAP_TIMEOUT:?}"
            ),
            (None, true) => "remote bootstrap exited before reporting status".into(),
            (None, false) => format!(
                "the bootstrap closed its output but did not exit within {BOOTSTRAP_TIMEOUT:?}"
            ),
        };
        bail!("failed to start muxloomd on {alias}: {detail}");
    };
    let fields: Vec<_> = status.split_whitespace().collect();
    match fields.as_slice() {
        [marker, "READY"] if *marker == BOOTSTRAP_MARKER => Ok((None, reader)),
        [marker, "HAVE", os, arch, fingerprint, version, generation]
            if *marker == BOOTSTRAP_MARKER =>
        {
            let current = crate::daemon::current_generation();
            let behind = remote_companion_is_behind(generation, version, &current);
            // A target that is not behind this controller needs nothing
            // deployed to it, so the release is not consulted at all: not for
            // the bytes it is running, and not for a replacement that could
            // only move it backwards. Asking first is what parked every launch
            // on a machine whose network has no route to GitHub, for the whole
            // retry budget of the checksum request.
            if !behind {
                if let Some(local) = companion_matching_fingerprint(options, os, arch, fingerprint)
                {
                    debug::log(
                        "bridge",
                        format!(
                            "target={alias} already runs {}; connecting without a companion release lookup",
                            local.display()
                        ),
                    );
                    writeln!(writer, "USE")?;
                    writer.flush()?;
                    return Ok((None, reader));
                }
                // It is not older than this controller and this controller
                // holds no copy of what it is running. Anything it could push
                // would move the machine backwards or sideways — the fleet-wide
                // form of the rule that a working tree is never deployed.
                debug::log(
                    "bridge",
                    format!(
                        "target={alias} runs muxloomd {generation}, not older than {current}; leaving it in place"
                    ),
                );
                writeln!(writer, "USE")?;
                writer.flush()?;
                return Ok((
                    Some(format!(
                        "{alias} runs muxloomd {version}, which is not older than this controller; leaving it in place"
                    )),
                    reader,
                ));
            }
            let (asset, notice) = match resolve_companion_asset(options, os, arch, progress) {
                Ok(asset) => asset,
                Err(error) => {
                    debug::log(
                        "bridge",
                        format!(
                            "target={alias} companion update unavailable; continuing compatible remote binary: {error:#}"
                        ),
                    );
                    writeln!(writer, "USE")?;
                    writer.flush()?;
                    return Ok((
                        Some(format!(
                            "companion update unavailable; continuing compatible remote generation ({error:#})"
                        )),
                        reader,
                    ));
                }
            };
            let expected = sha256_file(&asset)?;
            if !fingerprint.eq_ignore_ascii_case(&expected) {
                return deploy_remote_companion(
                    alias,
                    options,
                    &asset,
                    &notice,
                    os,
                    arch,
                    child,
                    reader,
                    writer,
                    stderr_lines,
                    progress,
                );
            }
            writeln!(writer, "USE")?;
            writer.flush()?;
            // The remote is behind this controller and already runs exactly
            // this asset, so the asset is that older build: a companion left
            // behind by an older build matches itself forever, and no release
            // copy of it can carry the machine forward.
            debug::log(
                "bridge",
                format!(
                    "target={alias} companion asset {} is muxloomd {generation}, not {current}; the remote cannot be updated from it",
                    asset.display(),
                ),
            );
            Ok((
                Some(format!(
                    "remote muxloomd {version} is an older build than this client and the {} companion asset is that same build, so it cannot be updated; rebuild or replace that asset",
                    companion_target_triple(os, arch).unwrap_or_else(|_| format!("{os}/{arch}"))
                )),
                reader,
            ))
        }
        [marker, "NEED", os, arch] if *marker == BOOTSTRAP_MARKER => {
            let (asset, notice) = resolve_companion_asset(options, os, arch, progress)?;
            deploy_remote_companion(
                alias,
                options,
                &asset,
                &notice,
                os,
                arch,
                child,
                reader,
                writer,
                stderr_lines,
                progress,
            )
        }
        _ => bail!(
            "invalid muxloomd bootstrap response from {alias}: {}",
            status.trim()
        ),
    }
}

/// Whether the companion a remote is running is an older build than this
/// controller - which is the only thing that makes an identical fingerprint
/// worth acting on.
///
/// Two builds of one release are told apart by the height in the generation
/// stamp, never by the version: a fleet running the nightlies between two
/// releases all answers `0.5.5`, and comparing that alone read every machine as
/// current however far back it had fallen. A companion too old to name its
/// generation answers with its version instead, which ranks below any numbered
/// build - exactly what that silence means.
///
/// A controller built by hand ranks above nothing here, so a working tree is
/// never deployed across a fleet; see [`crate::model::generation_is_behind`].
fn remote_companion_is_behind(generation: &str, version: &str, current: &str) -> bool {
    let running = match generation.trim() {
        "" | "unknown" => version,
        stamp => stamp,
    };
    crate::model::generation_is_behind(running, current)
}

/// Ask the target to fetch the companion itself, and only when what it would
/// fetch is byte-for-byte the asset we would otherwise push: the digest of the
/// local asset has to match the published release checksum. That keeps the
/// generation the controller decided on — a source build, a bundled asset — from
/// being quietly swapped for whatever the latest release happens to hold.
///
/// `Ok((None, _))` means the bytes still have to go down this pipe; the caller
/// pushes. An error means the bootstrap stream itself is no longer trustworthy,
/// and pushing into it would be worse than failing.
#[allow(clippy::too_many_arguments)]
fn pull_remote_companion<R: BufRead + Send + 'static>(
    alias: &str,
    options: &BridgeOptions,
    asset: &Path,
    os: &str,
    arch: &str,
    reader: R,
    writer: &mut impl Write,
    stderr_lines: Option<&Arc<Mutex<Vec<String>>>>,
    progress: &mut impl FnMut(TaskProgress),
) -> Result<(Option<String>, R)> {
    let Some((url, digest, triple)) = companion_release_match(options, asset, os, arch) else {
        return Ok((None, reader));
    };
    debug::log(
        "bridge",
        format!("target={alias} fetching its own {triple} companion from {url}"),
    );
    exchange_companion_pull(
        alias,
        &url,
        &digest,
        &triple,
        reader,
        writer,
        stderr_lines,
        progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn exchange_companion_pull<R: BufRead + Send + 'static>(
    alias: &str,
    url: &str,
    digest: &str,
    triple: &str,
    reader: R,
    writer: &mut impl Write,
    stderr_lines: Option<&Arc<Mutex<Vec<String>>>>,
    progress: &mut impl FnMut(TaskProgress),
) -> Result<(Option<String>, R)> {
    progress(TaskProgress::pending(format!(
        "{alias} is downloading its companion"
    )));
    writeln!(writer, "PULL {url} {digest}")?;
    writer.flush()?;
    let (status, reader) = read_bootstrap_line(
        alias,
        "the answer to its companion pull",
        reader,
        COMPANION_PULL_TIMEOUT,
        stderr_lines,
    )?;
    let Some(status) = status else {
        bail!("the bootstrap on {alias} closed while fetching its companion");
    };
    let status = status.trim();
    if status == format!("{BOOTSTRAP_MARKER} PULLED") {
        return Ok((
            Some(format!(
                "{alias} downloaded the {triple} muxloomd companion itself"
            )),
            reader,
        ));
    }
    if let Some(reason) = status.strip_prefix(&format!("{BOOTSTRAP_MARKER} PULLFAILED")) {
        debug::log(
            "bridge",
            format!(
                "target={alias} could not fetch its own companion ({}); pushing it",
                reason.trim()
            ),
        );
        return Ok((None, reader));
    }
    bail!("invalid bootstrap pull response from {alias}: {status}")
}

/// Which release a companion is fetched from: the rolling nightly tag for a
/// nightly controller, the newest tagged release for anything else.
///
/// A build follows the stream it came from, exactly as the updater does. A
/// nightly reading `releases/latest` could never carry a remote past the last
/// tagged release however far the fleet had moved on - it would fetch the very
/// build the remote was already running, find the fingerprints equal, and pin
/// the machine there.
fn companion_release_root() -> &'static str {
    if following_the_nightly_stream() {
        COMPANION_NIGHTLY_ROOT
    } else {
        COMPANION_RELEASE_ROOT
    }
}

/// Whether this build follows the nightly stream.
///
/// Only a controller ever resolves a companion asset, and only a controller
/// build carries the updater that knows the streams apart. The companion beside
/// a session answers no and never asks.
fn following_the_nightly_stream() -> bool {
    #[cfg(feature = "controller")]
    {
        crate::update::running_a_nightly()
    }
    #[cfg(not(feature = "controller"))]
    {
        false
    }
}

/// The release URL a target can fetch this exact asset from, if the published
/// checksum says the release holds the same bytes.
fn companion_release_match(
    options: &BridgeOptions,
    asset: &Path,
    os: &str,
    arch: &str,
) -> Option<(String, String, String)> {
    let triple = companion_target_triple(os, arch).ok()?;
    let asset_name = format!("muxloomd-{triple}{}", executable_suffix(os));
    let digest = sha256_file(asset).ok()?;
    let published = controller_fetch_text(
        &format!("{}/{asset_name}.sha256", companion_release_root()),
        &options.download_environment,
    )
    .ok()
    .and_then(|text| parse_sha256_checksum(&text).ok())?;
    if !published.eq_ignore_ascii_case(&digest) {
        debug::log(
            "bridge",
            format!(
                "companion asset {} is not the published {triple} release; it has to be pushed",
                asset.display()
            ),
        );
        return None;
    }
    Some((
        format!("{}/{asset_name}", companion_release_root()),
        digest,
        triple,
    ))
}

#[allow(clippy::too_many_arguments)]
fn deploy_remote_companion<R: BufRead + Send + 'static>(
    alias: &str,
    options: &BridgeOptions,
    asset: &Path,
    notice: &str,
    os: &str,
    arch: &str,
    child: &mut Child,
    reader: R,
    writer: &mut (impl Write + Send),
    stderr_lines: Option<&Arc<Mutex<Vec<String>>>>,
    progress: &mut impl FnMut(TaskProgress),
) -> Result<(Option<String>, R)> {
    let (pulled, reader) = pull_remote_companion(
        alias,
        options,
        asset,
        os,
        arch,
        reader,
        writer,
        stderr_lines,
        progress,
    )?;
    if let Some(pulled) = pulled {
        return Ok((Some(pulled), reader));
    }
    let mut file = fs::File::open(asset)
        .with_context(|| format!("failed to open companion asset {}", asset.display()))?;
    let size = file.metadata()?.len();
    debug::log(
        "bridge",
        format!(
            "target={alias} deploying {} bytes from {} for {os}/{arch}",
            size,
            asset.display()
        ),
    );
    writeln!(writer, "INSTALL {size}")?;
    push_companion_file(
        alias,
        child,
        writer,
        &mut file,
        size,
        stderr_lines,
        progress,
    )?;
    let (status, reader) = read_bootstrap_line(
        alias,
        "the word that its companion was installed",
        reader,
        BOOTSTRAP_TIMEOUT,
        stderr_lines,
    )?;
    let installed = format!("{BOOTSTRAP_MARKER} INSTALLED");
    if status.as_deref().map(str::trim) != Some(installed.as_str()) {
        bail!(
            "muxloomd deployment on {alias} did not complete: {}",
            status.as_deref().unwrap_or_default().trim()
        );
    }
    Ok((Some(notice.into()), reader))
}

/// How far the companion push has come, so the wait around it can be bounded
/// by progress rather than by the size of the asset.
struct PushMeter<'a> {
    label: String,
    written: &'a AtomicU64,
    total: u64,
    reported: u64,
    last_progress: Instant,
}

impl PushMeter<'_> {
    /// Report the bytes the writer thread has taken and fail once the count
    /// has stood still for [`COMPANION_PUSH_STALL_TIMEOUT`].
    ///
    /// The writer thread owns the pipe, so the counter it publishes after each
    /// [`COMPANION_PUSH_CHUNK`] is the only portable view of progress: while it
    /// is parked in `write_all` the count stands still. The error names the
    /// machine, the bytes that did go and whatever the remote said on stderr,
    /// so a full disk can be told from a login wrapper that consumes nothing.
    fn poll(
        &mut self,
        alias: &str,
        stderr_lines: Option<&Arc<Mutex<Vec<String>>>>,
        progress: &mut impl FnMut(TaskProgress),
    ) -> Result<()> {
        let bytes = self.written.load(Ordering::Relaxed).min(self.total);
        if bytes > self.reported {
            self.reported = bytes;
            self.last_progress = Instant::now();
            progress(TaskProgress::bytes(&self.label, bytes, Some(self.total)));
        }
        if self.last_progress.elapsed() < COMPANION_PUSH_STALL_TIMEOUT {
            return Ok(());
        }
        let said = stderr_lines
            .map(|lines| {
                lines
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .join("; ")
            })
            .filter(|said| !said.is_empty());
        let detail = match said {
            Some(said) => format!("; the remote said: {said}"),
            None => String::new(),
        };
        bail!(
            "the companion push to {alias} stalled after {} of {} bytes: the remote stopped \
             reading its stdin for {COMPANION_PUSH_STALL_TIMEOUT:?}{detail}",
            self.reported,
            self.total
        )
    }
}

/// Push the companion asset down the bootstrap pipe with a stall guard.
///
/// `write_all` on a pipe has no deadline of its own, and this runs on the
/// connect thread, which holds the per-target connect lock: a remote that
/// stops draining stdin used to wedge that lock forever. So a writer thread
/// owns the pipe, the main thread hands it one chunk at a time, and the meter
/// watches the count it publishes. The chunks are [`COMPANION_PUSH_CHUNK`]
/// pieces of each read, small enough that a blocking pipe acknowledges one
/// well inside the stall deadline, so a slow but working link shows progress
/// instead of looking dead. When the count stands still for
/// [`COMPANION_PUSH_STALL_TIMEOUT`] the bootstrap child is killed — which
/// closes the pipe and unblocks the writer — and the connection is abandoned
/// with an error. After the last chunk the writer is waited for under the same
/// guard, so a flush that never comes back cannot wedge it either.
///
/// A slow but working link may take as long as it needs, down to one
/// [`COMPANION_PUSH_CHUNK`] per [`COMPANION_PUSH_STALL_TIMEOUT`]; only
/// standing still fails.
#[allow(clippy::too_many_arguments)]
fn push_companion_file<W: Write + Send>(
    alias: &str,
    child: &mut Child,
    writer: &mut W,
    file: &mut fs::File,
    size: u64,
    stderr_lines: Option<&Arc<Mutex<Vec<String>>>>,
    progress: &mut impl FnMut(TaskProgress),
) -> Result<()> {
    let written = AtomicU64::new(0);
    let written = &written;
    let mut meter = PushMeter {
        label: format!("Uploading {alias} companion"),
        written,
        total: size,
        reported: 0,
        last_progress: Instant::now(),
    };
    progress(TaskProgress::bytes(&meter.label, 0, Some(size)));
    let (chunks, chunk_source) = mpsc::sync_channel::<Vec<u8>>(1);
    let (finished, completion) = mpsc::channel::<std::io::Result<()>>();
    thread::scope(|scope| {
        let _ = scope.spawn(move || {
            let sink = writer;
            let mut outcome = Ok(());
            for chunk in chunk_source {
                if let Err(error) = sink.write_all(&chunk) {
                    outcome = Err(error);
                    break;
                }
                written.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            if outcome.is_ok() {
                outcome = sink.flush();
            }
            let _ = finished.send(outcome);
        });
        // This closure owns the chunk channel, so every return below — the
        // `?` paths included — drops the sender and tells the writer that no
        // more chunks are coming.
        let attempt = (move || -> Result<()> {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let read = file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                // The writer publishes a count only after `write_all` of what
                // it is handed returns, and on a blocking pipe that is not
                // until the remote has drained all of it. So split the read:
                // the pipe sees small pieces and the meter sees movement long
                // before a whole buffer has gone.
                for piece in buffer[..read].chunks(COMPANION_PUSH_CHUNK) {
                    let mut pending = piece.to_vec();
                    loop {
                        match chunks.try_send(pending) {
                            Ok(()) => break,
                            Err(mpsc::TrySendError::Full(returned)) => {
                                pending = returned;
                                meter.poll(alias, stderr_lines, progress)?;
                                thread::sleep(COMPANION_PUSH_POLL_INTERVAL);
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                let reason = match completion.try_recv() {
                                    Ok(Err(error)) => error.to_string(),
                                    _ => "the remote closed the connection".into(),
                                };
                                bail!(
                                    "the companion push to {alias} stopped after {} of {size} \
                                     bytes: {reason}",
                                    meter.reported
                                )
                            }
                        }
                    }
                }
            }
            drop(chunks);
            loop {
                match completion.recv_timeout(COMPANION_PUSH_POLL_INTERVAL) {
                    Ok(Ok(())) => {
                        if meter.reported < size {
                            progress(TaskProgress::bytes(&meter.label, size, Some(size)));
                        }
                        return Ok(());
                    }
                    Ok(Err(error)) => {
                        return Err(error).with_context(|| {
                            format!(
                                "the companion push to {alias} failed after {} of {size} bytes",
                                meter.reported
                            )
                        });
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        meter.poll(alias, stderr_lines, progress)?;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => bail!(
                        "the companion push to {alias} stopped after {} of {size} bytes",
                        meter.reported
                    ),
                }
            }
        })();
        if attempt.is_err() {
            // The child's stdin is the pipe the writer is parked on: killing
            // it closes the pipe, and the scope below waits for the writer to
            // come back, so the connect thread can report instead of wedging.
            let _ = child.kill();
        }
        attempt
    })
}

/// The companions that ship beside (or below) the controller for one target
/// triple, in the order they are preferred.
///
/// Pure search, no release lookup: these are the assets a controller already
/// holds. [`resolve_companion_asset`] decides whether a found one is fresh
/// enough to deploy; [`companion_matching_fingerprint`] asks a narrower
/// question — whether a target is already running these exact bytes.
fn bundled_companion_candidates(triple: &str, executable: &str) -> Vec<PathBuf> {
    let Ok(current) = env::current_exe() else {
        return Vec::new();
    };
    let parent = current.parent().unwrap_or_else(|| Path::new("."));
    let mut candidates = vec![
        parent.join("companions").join(triple).join(executable),
        parent.join(format!("muxloomd-{triple}")),
    ];
    if current_target_triple().as_deref() == Some(triple) {
        candidates.insert(0, parent.join(executable));
    }
    if let Some(workspace) = parent.parent().and_then(Path::parent) {
        candidates.push(
            workspace
                .join("target")
                .join(triple)
                .join("release")
                .join(executable),
        );
    }
    candidates
}

/// A companion this controller already holds whose bytes are exactly what a
/// target is running, or `None` when the release has to be consulted.
///
/// The release lookup is what can park a connection on a network that cannot
/// see GitHub. A target that already runs a companion sitting here — the
/// configured asset, one bundled with the controller, or the copy verified
/// into the cache by an earlier download — needs nothing from the release to
/// be reached, so it is not asked for one. The generation stamp still decides
/// afterwards whether that build is current; this only answers the narrower
/// question of whether the bytes are the same.
fn companion_matching_fingerprint(
    options: &BridgeOptions,
    os: &str,
    arch: &str,
    fingerprint: &str,
) -> Option<PathBuf> {
    let triple = companion_target_triple(os, arch).ok()?;
    let executable = format!("muxloomd{}", executable_suffix(os));
    let mut candidates = Vec::new();
    if !options.bootstrap_binary.trim().is_empty() {
        let configured = expand_local_tilde(options.bootstrap_binary.trim());
        if configured.is_file() {
            candidates.push(configured);
        }
    }
    candidates.extend(bundled_companion_candidates(&triple, &executable));
    let cached = cached_companion_path(&triple, &executable);
    if cached.is_file() {
        candidates.push(cached);
    }
    candidates.into_iter().find(|candidate| {
        sha256_file(candidate).is_ok_and(|digest| digest.eq_ignore_ascii_case(fingerprint))
    })
}

fn resolve_companion_asset(
    options: &BridgeOptions,
    os: &str,
    arch: &str,
    progress: &mut impl FnMut(TaskProgress),
) -> Result<(PathBuf, String)> {
    let triple = companion_target_triple(os, arch)?;
    if !options.bootstrap_binary.trim().is_empty() {
        let path = expand_local_tilde(options.bootstrap_binary.trim());
        if path.is_file() {
            debug::log(
                "bridge",
                format!(
                    "using configured {triple} companion asset {}",
                    path.display()
                ),
            );
            return Ok((
                path,
                format!("deployed configured {triple} muxloomd companion"),
            ));
        }
        debug::log(
            "bridge",
            format!(
                "configured {triple} companion asset is missing: {}; trying packaged assets",
                path.display()
            ),
        );
    }
    let executable = format!("muxloomd{}", executable_suffix(os));
    let current = env::current_exe().context("failed to locate the muxloom executable")?;
    let candidates = bundled_companion_candidates(&triple, &executable);
    if let Some(path) = candidates.into_iter().find(|path| path.is_file()) {
        // A bundle ships companions built together with the controller; a
        // source tree can hold a cross-build from weeks ago that would pin
        // every remote to that stale generation. Trust a found asset only
        // when it is not clearly older than the controller itself.
        if bundled_asset_is_stale(&path, &current) {
            debug::log(
                "bridge",
                format!(
                    "ignoring stale {triple} companion asset {}; falling back to the release download/cache",
                    path.display()
                ),
            );
        } else {
            debug::log(
                "bridge",
                format!("using bundled {triple} companion asset {}", path.display()),
            );
            return Ok((
                path,
                format!("deployed bundled {triple} muxloomd companion"),
            ));
        }
    }
    debug::log(
        "bridge",
        format!(
            "no bundled {triple} companion asset; downloading the latest GitHub Release on the controller"
        ),
    );
    let (path, source) =
        download_latest_companion(
            &triple,
            &executable,
            &options.download_environment,
            progress,
        )
        .with_context(|| {
                format!(
                    "no bundled {triple} muxloomd asset and the controller could not fetch the latest GitHub Release"
                )
            })?;
    Ok((path, format!("deployed {triple} muxloomd {source}")))
}

/// How a companion asset was obtained, for the visible deployment notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionSource {
    Downloaded,
    VerifiedCache,
    /// The release checksum could not be fetched, so the previously verified
    /// cache was used; it may lag the latest release.
    StaleCache,
}

impl CompanionSource {
    fn describe(self) -> &'static str {
        match self {
            Self::Downloaded => "downloaded and checksum-verified from the latest GitHub Release",
            Self::VerifiedCache => "loaded from the checksum-verified controller cache",
            Self::StaleCache => {
                "loaded from the previously verified cache because GitHub was unreachable; \
                 it may be stale"
            }
        }
    }
}

/// Whether a companion asset found beside (or below) the controller is
/// clearly older than the controller executable itself. Bundles unpack with
/// their build-time stamps, so genuine siblings land within the slack; a
/// leftover cross-build from an earlier week does not.
fn bundled_asset_is_stale(asset: &Path, controller: &Path) -> bool {
    const SLACK: Duration = Duration::from_secs(60 * 60);
    let (Ok(asset_meta), Ok(controller_meta)) = (fs::metadata(asset), fs::metadata(controller))
    else {
        return false;
    };
    match (asset_meta.modified(), controller_meta.modified()) {
        (Ok(asset_time), Ok(controller_time)) => controller_time
            .duration_since(asset_time)
            .is_ok_and(|behind| behind > SLACK),
        _ => false,
    }
}

/// Refresh the controller-side companion cache from the latest release: the
/// local platform plus every triple already cached. This is what makes a
/// source-built controller able to update remote companions — and what the
/// unreachable-GitHub fallback later serves from. Returns a summary line.
pub fn refresh_companion_cache(environment: &[(String, String)]) -> Result<String> {
    let mut triples: Vec<String> = Vec::new();
    if let Some(triple) = current_target_triple() {
        triples.push(triple);
    }
    if let Ok(entries) = fs::read_dir(companion_cache_root()) {
        for entry in entries.flatten() {
            if let Some(triple) = entry.file_name().to_str()
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && !triples.iter().any(|known| known == triple)
            {
                triples.push(triple.to_string());
            }
        }
    }
    let mut refreshed = Vec::new();
    for triple in &triples {
        download_latest_companion(triple, "muxloomd", environment, &mut |_| {})
            .with_context(|| format!("failed to fetch the {triple} companion"))?;
        refreshed.push(triple.as_str());
    }
    Ok(format!(
        "companion cache refreshed for {}",
        refreshed.join(", ")
    ))
}

fn download_latest_companion(
    triple: &str,
    executable: &str,
    environment: &[(String, String)],
    progress: &mut impl FnMut(TaskProgress),
) -> Result<(PathBuf, &'static str)> {
    download_latest_companion_at(
        &companion_cache_root(),
        triple,
        executable,
        environment,
        progress,
    )
}

fn download_latest_companion_at(
    cache_root: &Path,
    triple: &str,
    executable: &str,
    environment: &[(String, String)],
    progress: &mut impl FnMut(TaskProgress),
) -> Result<(PathBuf, &'static str)> {
    let asset_name = format!(
        "muxloomd-{triple}{}",
        executable_suffix_for_name(executable)
    );
    let cache = companion_cache_dir(cache_root, triple);
    fs::create_dir_all(&cache)
        .with_context(|| format!("failed to create companion cache {}", cache.display()))?;
    let destination = cache.join(executable);
    let checksum_url = format!("{}/{asset_name}.sha256", companion_release_root());
    progress(TaskProgress::pending(format!(
        "Checking GitHub for a newer {triple} companion"
    )));
    let expected = match controller_fetch_text(&checksum_url, environment) {
        Ok(expected) => expected,
        Err(error) if destination.is_file() => {
            // The release checksum is unreachable — a proxy-less network that
            // cannot see GitHub, most often. The cached asset was verified
            // when it was downloaded; a possibly-stale companion beats none,
            // and the miss is said out loud rather than read as up to date.
            debug::log(
                "bridge",
                format!(
                    "companion release unreachable; using verified cache {}: {error:#}",
                    destination.display()
                ),
            );
            return Ok((destination, CompanionSource::StaleCache.describe()));
        }
        Err(error) => return Err(error).context("failed to fetch companion checksum"),
    };
    let expected = parse_sha256_checksum(&expected)?;
    if destination.is_file() && sha256_file(&destination).is_ok_and(|actual| actual == expected) {
        debug::log(
            "bridge",
            format!("using cached {triple} companion {}", destination.display()),
        );
        return Ok((destination, CompanionSource::VerifiedCache.describe()));
    }

    let partial = cache.join(format!(".{executable}.partial-{}", std::process::id()));
    let asset_url = format!("{}/{asset_name}", companion_release_root());
    let label = format!("Downloading {triple} companion");
    let result = controller_download(&asset_url, &partial, environment, |completed, total| {
        progress(TaskProgress::bytes(&label, completed, total));
    })
    .and_then(|_| {
        let actual = sha256_file(&partial)?;
        if actual != expected {
            bail!("companion checksum mismatch: expected {expected}, got {actual}");
        }
        if destination.exists() {
            fs::remove_file(&destination).with_context(|| {
                format!("failed to replace stale cache {}", destination.display())
            })?;
        }
        fs::rename(&partial, &destination).with_context(|| {
            format!(
                "failed to finalize companion download {}",
                destination.display()
            )
        })?;
        Ok(())
    });
    if let Err(error) = result {
        let _ = fs::remove_file(&partial);
        return Err(error);
    }
    debug::log(
        "bridge",
        format!(
            "downloaded latest {triple} companion from GitHub to {}",
            destination.display()
        ),
    );
    Ok((destination, CompanionSource::Downloaded.describe()))
}

fn executable_suffix_for_name(executable: &str) -> &'static str {
    if executable.ends_with(".exe") {
        ".exe"
    } else {
        ""
    }
}

fn companion_cache_root() -> PathBuf {
    if let Some(path) = env::var_os("MUXLOOM_CACHE_DIR") {
        return PathBuf::from(path).join("companions");
    }
    if let Some(path) = env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(path).join("muxloom/companions");
    }
    if let Some(path) = env::var_os("LOCALAPPDATA") {
        return PathBuf::from(path).join("Muxloom/cache/companions");
    }
    if let Some(home) = crate::config::home_dir_option() {
        return home.join(".cache/muxloom/companions");
    }
    env::temp_dir().join("muxloom-cache/companions")
}

/// The directory one triple's companions are cached in.
///
/// Two controllers of different streams share one cache root, and the asset
/// name is the same in both releases. Offline, the verified cache is used
/// as-is — so a nightly must not be handed the stable companion another
/// install left there, and the read and the write have to agree on which
/// directory that is.
fn companion_cache_dir(cache_root: &Path, triple: &str) -> PathBuf {
    if following_the_nightly_stream() {
        cache_root.join(triple).join(COMPANION_NIGHTLY_STREAM)
    } else {
        cache_root.join(triple)
    }
}

/// The cached companion for a triple, whether or not it exists.
fn cached_companion_path(triple: &str, executable: &str) -> PathBuf {
    companion_cache_dir(&companion_cache_root(), triple).join(executable)
}

fn controller_fetch_text(url: &str, environment: &[(String, String)]) -> Result<String> {
    #[cfg(feature = "controller")]
    {
        crate::http::fetch_text_bounded(url, environment, COMPANION_RELEASE_LOOKUP_SECS)
    }
    #[cfg(not(feature = "controller"))]
    {
        let _ = (url, environment);
        bail!("companion downloads require the controller feature")
    }
}

fn controller_download<F>(
    url: &str,
    destination: &Path,
    environment: &[(String, String)],
    on_progress: F,
) -> Result<()>
where
    F: FnMut(u64, Option<u64>),
{
    #[cfg(feature = "controller")]
    {
        crate::http::download(url, destination, environment, on_progress)
    }
    #[cfg(not(feature = "controller"))]
    {
        let _ = (url, destination, environment, on_progress);
        bail!("companion downloads require the controller feature")
    }
}

fn parse_sha256_checksum(value: &str) -> Result<String> {
    let checksum = value
        .split_whitespace()
        .next()
        .context("companion checksum file was empty")?;
    if checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("companion checksum file did not contain a SHA-256 digest");
    }
    Ok(checksum.to_ascii_lowercase())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)
        .with_context(|| format!("failed to open {} for checksum", path.display()))?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn companion_target_triple(os: &str, arch: &str) -> Result<String> {
    match (
        os.to_ascii_lowercase().as_str(),
        arch.to_ascii_lowercase().as_str(),
    ) {
        ("linux", "x86_64" | "amd64") => Ok("x86_64-unknown-linux-musl".into()),
        ("linux", "aarch64" | "arm64") => Ok("aarch64-unknown-linux-musl".into()),
        ("darwin", "arm64" | "aarch64") => Ok("aarch64-apple-darwin".into()),
        ("darwin", "x86_64" | "amd64") => Ok("x86_64-apple-darwin".into()),
        _ => bail!("unsupported muxloomd target platform {os}/{arch}"),
    }
}

fn current_target_triple() -> Option<String> {
    let os = match env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    companion_target_triple(os, env::consts::ARCH).ok()
}

fn executable_suffix(os: &str) -> &'static str {
    if os.eq_ignore_ascii_case("windows") {
        ".exe"
    } else {
        ""
    }
}

fn expand_local_tilde(value: &str) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/")
        && let Some(home) = crate::config::home_dir_option()
    {
        return home.join(rest);
    }
    PathBuf::from(value)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Clone, Default)]
pub struct BridgePool {
    connections: Arc<Mutex<HashMap<String, Arc<BridgeConnection>>>>,
    target_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    notices: Arc<Mutex<HashMap<String, String>>>,
    options: Arc<HashMap<String, BridgeOptions>>,
    default_options: BridgeOptions,
}

impl std::fmt::Debug for BridgePool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BridgePool")
            .field("connected_targets", &self.connected_targets())
            .field("configured_targets", &self.options.len())
            .finish()
    }
}

impl BridgePool {
    pub fn new(default_options: BridgeOptions, options: HashMap<String, BridgeOptions>) -> Self {
        Self {
            connections: Arc::new(Mutex::new(HashMap::new())),
            target_locks: Arc::new(Mutex::new(HashMap::new())),
            notices: Arc::new(Mutex::new(HashMap::new())),
            options: Arc::new(options),
            default_options,
        }
    }

    pub fn run_shell(
        &self,
        target_id: &str,
        alias: &str,
        script: &str,
        environment: &[(String, String)],
    ) -> Result<Output> {
        let connection = self.connection(target_id, Some(alias))?;
        match connection.run_shell(script, environment) {
            Ok(output) => Ok(output),
            Err(error) => {
                self.invalidate(target_id, &connection);
                Err(error)
            }
        }
    }

    pub fn list_sessions(&self, target: &Target) -> Result<Vec<DaemonSession>> {
        self.connection_for_target(target)?.list_sessions()
    }

    /// Only what the daemon is running, for a caller asking over and over.
    pub fn list_live_sessions(&self, target: &Target) -> Result<Vec<DaemonSession>> {
        self.connection_for_target(target)?.list_live_sessions()
    }

    /// One running session, for a round that is about one session.
    pub fn live_session(&self, target: &Target, session_id: &str) -> Result<Option<DaemonSession>> {
        self.connection_for_target(target)?.live_session(session_id)
    }

    /// One session by name, running or filed.
    pub fn known_session(
        &self,
        target: &Target,
        session_id: &str,
    ) -> Result<Option<DaemonSession>> {
        self.connection_for_target(target)?
            .known_session(session_id)
    }

    /// Who begat whom, without the sessions themselves.
    pub fn lineage(&self, target: &Target) -> Result<Vec<(String, Option<String>)>> {
        self.connection_for_target(target)?.lineage()
    }

    pub fn probe_executables(
        &self,
        target: &Target,
        executables: Vec<String>,
    ) -> Result<Vec<String>> {
        self.probe_executables_with_progress(target, executables, |_| {})
    }

    pub fn tcp_listener_ports(&self, target: &Target) -> Result<Vec<u16>> {
        self.connection_for_target(target)?.tcp_listener_ports()
    }

    pub fn probe_executables_with_progress(
        &self,
        target: &Target,
        executables: Vec<String>,
        progress: impl FnMut(TaskProgress),
    ) -> Result<Vec<String>> {
        self.connection_for_target_with_progress(target, progress)?
            .probe_executables(executables)
    }

    pub fn read_history(
        &self,
        target: &Target,
        session_id: String,
        offset_from_bottom: usize,
        lines: usize,
        rendered: bool,
    ) -> Result<BridgeHistory> {
        self.connection_for_target(target)?.read_history(
            session_id,
            offset_from_bottom,
            lines,
            rendered,
        )
    }

    /// The newest rendered rows of a session as a reader would lay them out:
    /// counted from the last drawn row, off the live screen when it holds
    /// them. See [`DaemonRequest::ReadHistory`].
    pub fn read_screen_page(
        &self,
        target: &Target,
        session_id: String,
        offset_from_bottom: usize,
        lines: usize,
    ) -> Result<BridgeHistory> {
        self.connection_for_target(target)?.read_history_from(
            session_id,
            offset_from_bottom,
            lines,
            true,
            true,
        )
    }

    pub fn search_history(
        &self,
        target: &Target,
        session_id: String,
        query: String,
        max_matches: usize,
    ) -> Result<Vec<DaemonHistoryMatch>> {
        self.connection_for_target(target)?
            .search_history(session_id, query, max_matches)
    }

    /// One machine's captures searched at once, without asking it for its
    /// sessions first.
    pub fn search_history_all(
        &self,
        target: &Target,
        query: &str,
        max_matches: usize,
        deep: bool,
    ) -> Result<(Vec<DaemonHistorySearchHit>, usize, usize)> {
        self.connection_for_target(target)?
            .search_history_all(query, max_matches, deep)
    }

    pub fn list_directory(&self, target: &Target, path: String) -> Result<DirectoryListing> {
        self.connection_for_target(target)?.list_directory(path)
    }

    pub fn list_threads(
        &self,
        target: &Target,
        kind: AgentKind,
        path: String,
        limit: usize,
    ) -> Result<Option<Vec<crate::daemon_protocol::DaemonThread>>> {
        self.connection_for_target(target)?
            .list_threads(kind, path, limit)
    }

    pub fn list_files(&self, target: &Target, path: String) -> Result<FileListing> {
        self.connection_for_target(target)?.list_files(path)
    }

    pub fn preview_file(&self, target: &Target, path: String, limit: usize) -> Result<FilePreview> {
        self.connection_for_target(target)?
            .preview_file(path, limit)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn launch(
        &self,
        target: &Target,
        session_id: String,
        kind: String,
        path: String,
        label: String,
        temporary: bool,
        executable: String,
        args: Vec<String>,
        environment: Vec<(String, String)>,
        created_at: u64,
        parent: Option<String>,
        powers: Option<crate::model::Powers>,
        initial_prompt: Option<String>,
        first_prompt: Option<String>,
        profile: Option<String>,
    ) -> Result<DaemonSession> {
        let connection = self.connection_for_target(target)?;
        let error = match connection.launch(
            session_id.clone(),
            kind.clone(),
            path.clone(),
            label.clone(),
            temporary,
            executable.clone(),
            args.clone(),
            environment.clone(),
            created_at,
            parent.clone(),
            powers.clone(),
            initial_prompt.clone(),
            first_prompt.clone(),
            profile.clone(),
        ) {
            Ok(session) => return Ok(session),
            Err(error) => error,
        };
        // A bridge that died under the request is not a machine without a
        // companion on it. The ordinary reason is a generation handover on the
        // far side, which costs every attached client its connection and hands
        // the sessions to the next daemon; remaking the connection is what a
        // client is for. Falling through to legacy tmux instead would leave a
        // session on the compatibility path for the rest of its life over a
        // gap measured in milliseconds.
        let draining = error
            .downcast_ref::<DaemonRefusal>()
            .is_some_and(|refusal| refusal.0.contains("draining"));
        if !draining && (connection.is_alive() || error.downcast_ref::<DaemonRefusal>().is_some()) {
            return Err(error);
        }
        crate::debug::log(
            "bridge",
            format!(
                "target={} lost the bridge under a launch ({error:#}); retrying on a new one",
                target.id
            ),
        );
        self.invalidate(&target.id, &connection);
        let connection = self.connection_for_target(target)?;
        // The daemon may well have started it before the connection went: the
        // keeper survives a handover and the next generation adopts it, so ask
        // before asking again. Filter out archived/dead records so an in-place
        // revival never mistakes the still-archived record for a live launch.
        if let Ok(sessions) = connection.list_sessions()
            && let Some(started) = sessions
                .into_iter()
                .find(|session| session.id == session_id && !session.archived && !session.dead)
        {
            return Ok(started);
        }
        // Not finding it there does not mean it never landed. The daemon takes
        // the session into its index at the *end* of a launch it may still be
        // part way through, and this is a second connection asking - so the
        // question above can arrive while the first attempt is still running
        // and get a truthful "no" that stops being true a moment later. Ask
        // again if the relaunch is refused: whatever the far side says, a
        // session under this id being there afterwards means the first attempt
        // did land, and that session is the one this call was asking for. Asked
        // by looking rather than by reading the refusal, because the wording of
        // it belongs to whichever generation of muxloomd is on the far side.
        // This look cannot be early the way the first one was: the daemon
        // refuses a resume only once it has found the session in the very index
        // `list_sessions` reads back, so a refusal in hand means the answer to
        // this question had already settled before it was sent.
        let error = match connection.launch(
            session_id.clone(),
            kind,
            path,
            label,
            temporary,
            executable,
            args,
            environment,
            created_at,
            parent,
            powers,
            initial_prompt,
            first_prompt,
            profile,
        ) {
            Ok(session) => return Ok(session),
            Err(error) => error,
        };
        if let Ok(sessions) = connection.list_sessions()
            && let Some(started) = sessions
                .into_iter()
                .find(|session| session.id == session_id && !session.archived && !session.dead)
        {
            return Ok(started);
        }
        Err(error)
    }

    pub fn archive(&self, target: &Target, session_id: String) -> Result<()> {
        self.connection_for_target(target)?.archive(session_id)
    }

    pub fn archive_alone(&self, target: &Target, session_id: String) -> Result<()> {
        self.connection_for_target(target)?
            .archive_alone(session_id)
    }

    pub fn profiles(
        &self,
        target: &Target,
        request: DaemonRequest,
    ) -> Result<Vec<crate::profiles::ProfileInfo>> {
        self.connection_for_target(target)?.profiles(request)
    }

    pub fn set_session_profile_auto(
        &self,
        target: &Target,
        session_id: String,
        profile_auto: bool,
    ) -> Result<()> {
        self.connection_for_target(target)?
            .set_session_profile_auto(session_id, profile_auto)
    }

    pub fn set_label(&self, target: &Target, session_id: String, label: String) -> Result<()> {
        self.connection_for_target(target)?
            .set_label(session_id, label)
    }

    pub fn set_label_with_role(
        &self,
        target: &Target,
        session_id: String,
        label: String,
        role: Option<String>,
    ) -> Result<()> {
        self.connection_for_target(target)?
            .set_label_with_role(session_id, label, role)
    }

    pub fn send_input(&self, target: &Target, session_id: String, bytes: Vec<u8>) -> Result<()> {
        self.connection_for_target(target)?
            .send_input(session_id, bytes)
    }

    pub fn set_trigger(&self, target: &Target, trigger: Trigger) -> Result<Trigger> {
        self.connection_for_target(target)?.set_trigger(trigger)
    }

    pub fn list_triggers(
        &self,
        target: &Target,
        session_id: Option<String>,
    ) -> Result<Vec<Trigger>> {
        self.connection_for_target(target)?
            .list_triggers(session_id)
    }

    pub fn delete_trigger(&self, target: &Target, id: String) -> Result<()> {
        self.connection_for_target(target)?.delete_trigger(id)
    }

    pub fn talk_post(&self, target: &Target, draft: TalkDraft) -> Result<TalkMessage> {
        self.connection_for_target(target)?.talk_post(draft)
    }

    pub fn talk_clear(&self, target: &Target) -> Result<usize> {
        self.connection_for_target(target)?.talk_clear()
    }

    pub fn talk_read(&self, target: &Target, filter: TalkFilter) -> Result<TalkPage> {
        self.connection_for_target(target)?.talk_read(filter)
    }

    pub fn talk_status(&self, target: &Target, label: Option<String>) -> Result<TalkState> {
        self.connection_for_target(target)?.talk_status(label)
    }

    pub fn talk_fetch(&self, target: &Target, from: TalkVector, limit: usize) -> Result<TalkBatch> {
        self.connection_for_target(target)?.talk_fetch(from, limit)
    }

    pub fn talk_deliver(
        &self,
        target: &Target,
        draft: TalkDraft,
        deliver: TalkDeliver,
        reply_expected: bool,
    ) -> Result<(TalkMessage, String, Option<String>)> {
        self.connection_for_target(target)?
            .talk_deliver(draft, deliver, reply_expected)
    }

    pub fn talk_deliver_with_submit(
        &self,
        target: &Target,
        draft: TalkDraft,
        deliver: TalkDeliver,
        reply_expected: bool,
        submit: bool,
    ) -> Result<(TalkMessage, String, Option<String>)> {
        self.connection_for_target(target)?
            .talk_deliver_with_submit(draft, deliver, reply_expected, submit)
    }

    pub fn talk_append(&self, target: &Target, batch: TalkBatch, sender: &str) -> Result<usize> {
        self.connection_for_target(target)?
            .talk_append(batch, sender)
    }

    pub fn relay_poll(
        &self,
        target: &Target,
        peers: Vec<RelayPeer>,
        via: &str,
        who: &str,
    ) -> Result<(Vec<RelayJob>, Vec<RelayPeer>)> {
        self.connection_for_target(target)?
            .relay_poll(peers, via, who)
    }

    pub fn relay_complete(
        &self,
        target: &Target,
        id: String,
        ok: bool,
        output: String,
    ) -> Result<()> {
        self.connection_for_target(target)?
            .relay_complete(id, ok, output)
    }

    pub fn relay_submit(
        &self,
        target: &Target,
        tool: &str,
        arguments: &str,
        session: &str,
    ) -> Result<String> {
        self.connection_for_target(target)?
            .relay_submit(tool, arguments, session)
    }

    pub fn relay_result(&self, target: &Target, id: &str) -> Result<RelayAnswer> {
        self.connection_for_target(target)?.relay_result(id)
    }

    pub fn channels_get(
        &self,
        target: &Target,
    ) -> Result<Option<(ChannelSet, Vec<ChannelReceipt>)>> {
        self.connection_for_target(target)?.channels_get()
    }

    pub fn drain_alerts(&self, target: &Target) -> Result<Vec<ParentAlert>> {
        self.connection_for_target(target)?.drain_alerts()
    }

    pub fn channel_sent(&self, target: &Target, receipt: ChannelReceipt) -> Result<()> {
        self.connection_for_target(target)?.channel_sent(receipt)
    }

    pub fn channels_put(&self, target: &Target, set: &ChannelSet) -> Result<()> {
        self.connection_for_target(target)?.channels_put(set)
    }

    /// The serving daemon's pid and client count.
    pub fn daemon_status(&self, target: &Target) -> Result<(u32, usize)> {
        self.connection_for_target(target)?.daemon_status()
    }

    pub fn delete(&self, target: &Target, session_id: String) -> Result<()> {
        self.connection_for_target(target)?.delete(session_id)
    }

    pub fn resize(
        &self,
        target: &Target,
        session_id: String,
        columns: u16,
        rows: u16,
    ) -> Result<()> {
        self.connection_for_target(target)?
            .resize(session_id, columns, rows)
    }

    /// Resize over the bridge this target already has, without waiting for the
    /// acknowledgement and without ever opening a connection. A target with no
    /// live bridge has no attached terminal to resize, and re-attaching sends
    /// the current size anyway, so that case is a no-op rather than a stall.
    pub fn resize_detached(
        &self,
        target: &Target,
        session_id: String,
        columns: u16,
        rows: u16,
    ) -> Result<()> {
        let Some(connection) = self.live_connection(&target.id) else {
            return Ok(());
        };
        connection.resize_detached(session_id, columns, rows)
    }

    pub fn open_pty(
        &self,
        target: &Target,
        session_id: String,
        columns: u16,
        rows: u16,
        scrollback_rows: usize,
    ) -> Result<BridgeStream> {
        self.connection_for_target(target)?
            .open_pty(session_id, columns, rows, scrollback_rows)
    }

    pub fn open_tcp(&self, target: &Target, host: String, port: u16) -> Result<BridgeStream> {
        self.connection_for_target(target)?.open_tcp(host, port)
    }

    pub fn ensure_tcp_forward(&self, target: &Target) -> Result<()> {
        self.connection_for_target(target)?
            .require_capability("tcp-forward-v1")
    }

    pub fn download_file(
        &self,
        target: &Target,
        remote_path: String,
        destination: &std::path::Path,
        mut progress: impl FnMut(u64),
    ) -> Result<()> {
        let connection = self.connection_for_target(target)?;
        let mut stream = connection.open_file(remote_path, 0, None, false)?;
        let mut file = std::fs::File::create(destination)
            .with_context(|| format!("failed to create {}", destination.display()))?;
        let mut transferred = 0u64;
        while !stream.is_closed() {
            if let Some(bytes) = stream.read_timeout(REQUEST_TIMEOUT)? {
                file.write_all(&bytes)?;
                transferred = transferred.saturating_add(bytes.len() as u64);
                progress(transferred);
            }
        }
        file.flush()?;
        Ok(())
    }

    /// Read up to `limit` bytes of a remote file over the chunked,
    /// flow-controlled file stream. Used to finish a preview whose body does
    /// not fit in one response frame, so the transfer stays bounded per frame
    /// no matter how big the file is — and bounded overall, because a preview
    /// nobody can scroll to the end of is not worth the wait or the memory.
    pub fn read_file(&self, target: &Target, path: String, limit: u64) -> Result<Vec<u8>> {
        self.read_file_window(target, path, 0, limit)
    }

    /// Read at most `length` bytes of a remote file starting at `offset`.
    /// Watches use it to carry only the end of a file too large to preview
    /// whole, so the transfer is bounded by the window rather than the file.
    pub fn read_file_window(
        &self,
        target: &Target,
        path: String,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>> {
        let connection = self.connection_for_target(target)?;
        let mut stream = connection.open_file(path, offset, Some(length), false)?;
        let mut bytes = Vec::new();
        while !stream.is_closed() {
            if let Some(chunk) = stream.read_timeout(REQUEST_TIMEOUT)? {
                bytes.extend_from_slice(&chunk);
            }
        }
        bytes.truncate(length as usize);
        Ok(bytes)
    }

    /// Read a remote file from `offset` to its end. An agent's transcript is
    /// appended to and never rewritten, so a backup that already holds the
    /// first `offset` bytes of one asks for the rest rather than pulling the
    /// whole conversation down again. Fails when the file is shorter than
    /// `offset`, which is how the caller learns it is no longer the same file.
    pub fn read_file_from(&self, target: &Target, path: String, offset: u64) -> Result<Vec<u8>> {
        let connection = self.connection_for_target(target)?;
        let mut stream = connection.open_file(path, offset, None, false)?;
        let mut bytes = Vec::new();
        while !stream.is_closed() {
            if let Some(chunk) = stream.read_timeout(REQUEST_TIMEOUT)? {
                bytes.extend_from_slice(&chunk);
            }
        }
        Ok(bytes)
    }

    pub fn open_media(
        &self,
        target: &Target,
        path: String,
        offset: u64,
        length: Option<u64>,
    ) -> Result<BridgeStream> {
        self.connection_for_target(target)?
            .open_file(path, offset, length, true)
    }

    pub fn upload_file(
        &self,
        target: &Target,
        local_path: &std::path::Path,
        remote_path: String,
        progress: impl FnMut(u64, u64),
    ) -> Result<()> {
        self.connection_for_target(target)?
            .upload_file(local_path, remote_path, progress)
    }

    fn connection_for_target(&self, target: &Target) -> Result<Arc<BridgeConnection>> {
        self.connection_for_target_with_progress(target, |_| {})
    }

    fn connection_for_target_with_progress(
        &self,
        target: &Target,
        progress: impl FnMut(TaskProgress),
    ) -> Result<Arc<BridgeConnection>> {
        match &target.transport {
            Transport::Local => self.connection_with_progress(&target.id, None, progress),
            Transport::Ssh { alias } => {
                self.connection_with_progress(&target.id, Some(alias), progress)
            }
        }
    }

    fn connection(&self, target_id: &str, alias: Option<&str>) -> Result<Arc<BridgeConnection>> {
        self.connection_with_progress(target_id, alias, |_| {})
    }

    fn connection_with_progress(
        &self,
        target_id: &str,
        alias: Option<&str>,
        mut progress: impl FnMut(TaskProgress),
    ) -> Result<Arc<BridgeConnection>> {
        let target_lock = self
            .target_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(target_id.into())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _connecting = target_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(connection) = connections.get(target_id)
                && connection.is_alive()
            {
                return Ok(Arc::clone(connection));
            }
            connections.remove(target_id);
        }
        let options = self.options.get(target_id).unwrap_or(&self.default_options);
        let (connection, notice) = match alias {
            Some(alias) => {
                BridgeConnection::connect_ssh_with_progress(alias, options, &mut progress)?
            }
            None => {
                progress(TaskProgress::pending("Starting local companion"));
                (BridgeConnection::connect_local(&options.command)?, None)
            }
        };
        self.connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(target_id.into(), Arc::clone(&connection));
        if let Some(notice) = notice {
            self.notices
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(target_id.into(), notice);
        }
        Ok(connection)
    }

    fn invalidate(&self, target_id: &str, connection: &Arc<BridgeConnection>) {
        let removed = {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if connections
                .get(target_id)
                .is_some_and(|current| Arc::ptr_eq(current, connection))
            {
                connections.remove(target_id)
            } else {
                None
            }
        };
        if let Some(connection) = removed {
            connection.state.shutdown();
        }
    }

    pub fn connected_targets(&self) -> usize {
        self.connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter(|connection| connection.is_alive())
            .count()
    }

    pub fn take_notice(&self, target_id: &str) -> Option<String> {
        self.notices
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(target_id)
    }

    pub fn record_notice(&self, target_id: &str, notice: impl Into<String>) {
        self.notices
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(target_id.into(), notice.into());
    }

    pub fn is_connected(&self, target_id: &str) -> bool {
        self.live_connection(target_id).is_some()
    }

    /// Drop the target's bridge so the next operation reconnects, re-running
    /// bootstrap — and with it the companion update and generation handover.
    pub fn disconnect(&self, target_id: &str) {
        let removed = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(target_id);
        if let Some(connection) = removed {
            connection.state.shutdown();
        }
    }

    /// The version of the daemon the target's live bridge talks to. `None`
    /// means no live bridge rather than "current"; safe on the render loop.
    pub fn daemon_version(&self, target_id: &str) -> Option<String> {
        self.live_connection(target_id)?
            .state
            .daemon_version
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The generation stamp of that same daemon, which names the build and not
    /// only the version. `None` for no live bridge; empty for a daemon from
    /// before the stamp travelled in the handshake.
    pub fn daemon_generation(&self, target_id: &str) -> Option<String> {
        self.live_connection(target_id)?
            .state
            .daemon_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Smoothed round-trip time in milliseconds measured on this target's live
    /// bridge, or `None` when no bridge is connected yet. Safe on the render
    /// loop (atomic load, never dials).
    pub fn target_rtt_ms(&self, target_id: &str) -> Option<u64> {
        let rtt = self
            .live_connection(target_id)?
            .state
            .smoothed_rtt_ms
            .load(Ordering::Relaxed);
        (rtt > 0).then_some(rtt)
    }

    /// The target's established bridge, if it has one. Unlike
    /// [`Self::connection_for_target`] this never connects and never waits on
    /// the per-target connect lock, so callers on the render loop stay
    /// responsive while another thread is dialling.
    fn live_connection(&self, target_id: &str) -> Option<Arc<BridgeConnection>> {
        self.connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(target_id)
            .filter(|connection| connection.is_alive())
            .map(Arc::clone)
    }
}

#[cfg(unix)]
fn exit_status(exit_code: i32) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(exit_code << 8)
}

#[cfg(windows)]
fn exit_status(exit_code: i32) -> std::process::ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(exit_code as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;

    /// The suite ran on somebody's own machine and reached straight into it.
    /// A `Runtime` built from a default config asks the local target for its
    /// sessions, that opens a companion, and the companion inherits the
    /// environment it was spawned with — so with nothing set it attached to
    /// the developer's live daemon, listed the agents they had running, and,
    /// because a hand-made build outranks an installed one, retired that
    /// daemon and left `target/debug/muxloomd` serving their fleet. One
    /// machine's log had two hundred and thirty-four of those.
    #[test]
    fn a_test_build_will_not_open_the_machine_s_own_companion() {
        assert!(
            std::env::var_os("MUXLOOMD_STATE_DIR").is_none(),
            "nothing in this binary may point the whole process at a daemon; \
             a suite that needs one gives it to the child it starts"
        );
        let error = BridgeConnection::connect_local("muxloomd")
            .err()
            .expect("a test must not be handed the machine's own daemon");
        assert!(
            format!("{error:#}").contains("MUXLOOMD_STATE_DIR"),
            "and it must say what was missing: {error:#}"
        );
    }

    /// The daemon refuses a listener scan on a platform that cannot serve it
    /// (macOS), and that refusal has to reach the caller as the reason. It is
    /// already the generic request path's job to turn an Error reply into the
    /// error; this pins it for the listener call, whose own match would
    /// otherwise read as "unexpected response".
    #[cfg(unix)]
    #[test]
    fn a_tcp_listener_error_reply_reaches_the_caller_verbatim() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let reader = client.try_clone().unwrap();
        let connection = BridgeConnection::from_parts("test".into(), reader, client, None);
        connection
            .state
            .capabilities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert("tcp-listeners-v1".into());
        let server_thread = thread::spawn(move || {
            let frame = Frame::read_from(&mut server).unwrap().unwrap();
            assert!(matches!(
                frame.decode_json::<DaemonRequest>().unwrap(),
                DaemonRequest::ListTcpListeners
            ));
            Frame::json(
                FrameKind::Response,
                0,
                frame.request_id,
                &DaemonResponse::Error {
                    message: "listing TCP listeners is only supported on Linux companions".into(),
                },
            )
            .unwrap()
            .write_to(&mut server)
            .unwrap();
        });
        let error = connection
            .tcp_listener_ports()
            .expect_err("an error reply must not read as a listener list");
        assert!(
            error.to_string().contains("only supported on Linux"),
            "the daemon's reason must survive the request: {error:#}"
        );
        assert!(
            !error
                .to_string()
                .contains("unexpected TCP-listener response"),
            "an error reply is not an unexpected reply: {error:#}"
        );
        server_thread.join().unwrap();
        connection.state.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn tcp_streams_are_not_sent_to_an_older_companion_generation() {
        let (client, server) = UnixStream::pair().unwrap();
        let reader = client.try_clone().unwrap();
        let connection = BridgeConnection::from_parts("old-daemon".into(), reader, client, None);
        let error = connection
            .open_tcp("127.0.0.1".into(), 3000)
            .err()
            .expect("missing capability must reject the stream");
        assert!(error.to_string().contains("predates tcp-forward-v1"));
        connection.state.shutdown();
        drop(server);
    }

    /// A cross-build left in the workspace weeks ago must not pin every
    /// remote to its stale generation: it only counts as a sibling of the
    /// controller when their build stamps roughly agree.
    #[test]
    fn a_stale_workspace_companion_is_ignored_in_favour_of_the_release() {
        let root = std::env::temp_dir().join(format!(
            "muxloom-stale-asset-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let controller = root.join("muxloom");
        let asset = root.join("muxloomd-cross");
        fs::write(&controller, b"controller").unwrap();
        fs::write(&asset, b"asset").unwrap();

        // Same build round: trusted.
        assert!(!bundled_asset_is_stale(&asset, &controller));

        // An asset from a much earlier build round: ignored.
        let old = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        let file = fs::File::options().write(true).open(&asset).unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        assert!(bundled_asset_is_stale(&asset, &controller));
        fs::remove_dir_all(root).unwrap();
    }

    /// GitHub being unreachable must degrade to the previously verified cache
    /// with a visible "may be stale" source, not to no companion at all — and
    /// with nothing cached it must still be an error.
    #[test]
    fn an_unreachable_release_falls_back_to_the_verified_companion_cache() {
        let root = std::env::temp_dir().join(format!(
            "muxloom-companion-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos()
        ));
        let triple = "x86_64-unknown-linux-musl";
        fs::create_dir_all(root.join(triple)).unwrap();
        fs::write(root.join(triple).join("muxloomd"), b"cached-companion").unwrap();
        // A proxy nothing listens on makes every fetch fail immediately.
        let unreachable = vec![
            ("HTTPS_PROXY".to_string(), "http://127.0.0.1:1".to_string()),
            ("HTTP_PROXY".to_string(), "http://127.0.0.1:1".to_string()),
        ];

        let (path, source) =
            download_latest_companion_at(&root, triple, "muxloomd", &unreachable, &mut |_| {})
                .unwrap();
        assert_eq!(path, root.join(triple).join("muxloomd"));
        assert!(source.contains("may be stale"), "{source}");

        let error = download_latest_companion_at(
            &root,
            "aarch64-unknown-linux-musl",
            "muxloomd",
            &unreachable,
            &mut |_| {},
        )
        .expect_err("no cache and no network must stay an error");
        assert!(error.to_string().contains("checksum"), "{error:#}");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn handshake_records_the_running_daemon_version_for_the_update_indicator() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let reader = client.try_clone().unwrap();
        let connection = BridgeConnection::from_parts("test".into(), reader, client, None);
        let server_thread = thread::spawn(move || {
            let hello = Frame::read_from(&mut server).unwrap().unwrap();
            Frame::json(
                FrameKind::Response,
                0,
                hello.request_id,
                &DaemonResponse::Hello {
                    daemon_version: "0.3.0".into(),
                    protocol_version: PROTOCOL_VERSION,
                    pid: 1,
                    capabilities: vec!["pty-v1".into()],
                    daemon_generation: "0.3.0:protocol-1:abc:7:1-1".into(),
                },
            )
            .unwrap()
            .write_to(&mut server)
            .unwrap();
            server
        });
        let connection = BridgeConnection::handshake(connection, "test").unwrap();
        assert_eq!(
            connection.state.daemon_version.lock().unwrap().as_deref(),
            Some("0.3.0")
        );
        connection.state.shutdown();
        drop(server_thread.join().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn one_connection_correlates_parallel_shell_responses() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let reader = client.try_clone().unwrap();
        let connection = BridgeConnection::from_parts("test".into(), reader, client, None);
        let server_thread = thread::spawn(move || {
            let first = Frame::read_from(&mut server).unwrap().unwrap();
            let second = Frame::read_from(&mut server).unwrap().unwrap();
            for frame in [second, first] {
                Frame::data(
                    stream::STDOUT,
                    frame.request_id,
                    &frame.request_id.to_be_bytes(),
                    true,
                )
                .write_to(&mut server)
                .unwrap();
                Frame::json(
                    FrameKind::Response,
                    0,
                    frame.request_id,
                    &DaemonResponse::ShellComplete { exit_code: 0 },
                )
                .unwrap()
                .write_to(&mut server)
                .unwrap();
            }
        });
        let (left, right) = thread::scope(|scope| {
            let left = scope.spawn(|| connection.run_shell("left", &[]));
            let right = scope.spawn(|| connection.run_shell("right", &[]));
            (
                left.join().unwrap().unwrap(),
                right.join().unwrap().unwrap(),
            )
        });
        assert_ne!(left.stdout, right.stdout);
        server_thread.join().unwrap();
        connection.state.shutdown();
    }

    /// The render loop writes keystrokes and resizes itself, so a peer that has
    /// stopped reading must never stall the caller — the writer thread absorbs
    /// the backlog up to the queue budget.
    #[cfg(unix)]
    #[test]
    fn writes_do_not_block_the_caller_when_the_peer_stops_reading() {
        let (client, server) = UnixStream::pair().unwrap();
        let reader = client.try_clone().unwrap();
        let connection = BridgeConnection::from_parts("test".into(), reader, client, None);
        // Nothing ever reads `server`, so the socket buffer fills within a few
        // frames; a synchronous write would wedge here.
        let payload = vec![7u8; 64 * 1024];
        let started = Instant::now();
        for _ in 0..16 {
            connection
                .write_frame(Frame::data(stream::PTY_BASE, 0, &payload, false))
                .unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        connection.state.shutdown();
        drop(server);
    }

    /// Resizes are issued from the render loop on every layout change, so they
    /// are fire-and-forget: the frame goes out but no reply is awaited.
    #[cfg(unix)]
    #[test]
    fn detached_resize_sends_a_frame_without_awaiting_a_reply() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let reader = client.try_clone().unwrap();
        let connection = BridgeConnection::from_parts("test".into(), reader, client, None);
        connection
            .resize_detached("muxloom-demo".into(), 120, 40)
            .unwrap();
        let frame = Frame::read_from(&mut server).unwrap().unwrap();
        assert_eq!(frame.kind, FrameKind::Request);
        match frame.decode_json::<DaemonRequest>().unwrap() {
            DaemonRequest::Resize {
                session_id,
                columns,
                rows,
            } => {
                assert_eq!(session_id, "muxloom-demo");
                assert_eq!((columns, rows), (120, 40));
            }
            other => panic!("unexpected request: {other:?}"),
        }
        // No pending entry was registered, so nothing is waiting on a response.
        assert!(connection.state.pending.lock().unwrap().is_empty());
        connection.state.shutdown();
    }

    #[test]
    fn bootstrap_maps_remote_platforms_and_accepts_an_explicit_asset() {
        assert_eq!(
            companion_target_triple("Linux", "x86_64").unwrap(),
            "x86_64-unknown-linux-musl"
        );
        assert_eq!(
            companion_target_triple("Darwin", "arm64").unwrap(),
            "aarch64-apple-darwin"
        );
        let asset = env::temp_dir().join(format!("muxloomd-bootstrap-{}", std::process::id()));
        fs::write(&asset, b"companion").unwrap();
        let options = BridgeOptions {
            bootstrap_binary: asset.display().to_string(),
            ..BridgeOptions::default()
        };
        assert_eq!(
            resolve_companion_asset(&options, "Linux", "x86_64", &mut |_| {})
                .unwrap()
                .0,
            asset
        );
        fs::remove_file(asset).unwrap();
    }

    #[test]
    fn companions_are_fetched_from_the_stream_this_build_came_from() {
        // The nightly is a prerelease, so `releases/latest` steps over it: the
        // tag has to be named, and naming it wrong would send a whole fleet of
        // nightlies back to the last tagged release.
        assert_eq!(COMPANION_NIGHTLY_STREAM, crate::update::NIGHTLY_TAG);
        assert!(COMPANION_NIGHTLY_ROOT.ends_with(COMPANION_NIGHTLY_STREAM));
        assert_ne!(COMPANION_RELEASE_ROOT, COMPANION_NIGHTLY_ROOT);
        assert_eq!(
            companion_release_root() == COMPANION_NIGHTLY_ROOT,
            crate::update::running_a_nightly()
        );
    }

    #[test]
    fn a_remote_companion_of_the_same_version_is_behind_when_its_build_is_older() {
        // Every nightly between two releases carries one version, so the height
        // is the whole answer. A remote 40 commits back used to read as current
        // and stay pinned there.
        let current = "0.5.5:protocol-1:bbbbbbb:435:mine";
        assert!(remote_companion_is_behind(
            "0.5.5:protocol-1:aaaaaaa:172:theirs",
            "0.5.5",
            current
        ));
        assert!(!remote_companion_is_behind(
            "0.5.5:protocol-1:aaaaaaa:435:theirs",
            "0.5.5",
            current
        ));
        // Too old to name its generation: the version is all it can say, and
        // that ranks below any counted build - which is what the silence means.
        assert!(remote_companion_is_behind("unknown", "0.5.5", current));
        assert!(remote_companion_is_behind("", "0.5.5", current));
        // A working tree ranks above nothing across the wire, or every remote
        // would be handed whatever a developer had just compiled.
        assert!(!remote_companion_is_behind(
            "0.5.5:protocol-1:aaaaaaa:172:theirs",
            "0.5.5",
            "0.5.5:protocol-1:local:local:mine"
        ));
    }

    #[test]
    fn bootstrap_script_updates_missing_or_stale_companions_in_place() {
        let script = remote_bootstrap_script("~/.local/bin/muxloomd", &[]);
        assert!(script.contains(BOOTSTRAP_MARKER));
        assert!(script.contains("uname -s"));
        assert!(script.contains("binary-sha256"));
        assert!(script.contains("HAVE %s %s %s %s %s"));
        // The reported generation is what keeps a companion left behind by an
        // older build of this same version from matching its own fingerprint
        // forever; the version is the fallback for one too old to have this
        // subcommand at all.
        assert!(script.contains("--version"));
        assert!(script.contains("version=${version##* }"));
        assert!(script.contains("\"$candidate\" generation"));
        assert!(script.contains("INSTALL "));
        assert!(script.contains("head -c \"$muxloom_size\""));
        assert!(script.contains("mv -f \"$temporary\" \"$installed\""));
        assert!(script.contains("exec \"$installed\" bridge"));
        // A pull the target cannot complete is reported rather than fatal, so
        // the loop is still there to receive the pushed bytes.
        assert!(script.contains("PULLFAILED %s"));
        assert!(script.contains("while IFS= read -r muxloom_action"));

        // The host's own environment reaches the fetch, and nothing else.
        let script = remote_bootstrap_script(
            "muxloomd",
            &[
                ("HTTPS_PROXY".into(), "http://box:8118".into()),
                ("not a name".into(), "ignored".into()),
            ],
        );
        assert!(script.contains("export HTTPS_PROXY='http://box:8118'"));
        assert!(!script.contains("ignored"));
    }

    #[cfg(unix)]
    #[test]
    fn the_bootstrap_installs_what_it_pulled_and_falls_back_to_the_push() {
        use std::io::BufReader as StdBufReader;

        let has_curl = Command::new("sh")
            .args(["-c", "command -v curl >/dev/null 2>&1"])
            .status()
            .is_ok_and(|status| status.success());
        if !has_curl {
            return;
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "muxloom-bootstrap-pull-{}-{nonce}",
            std::process::id()
        ));
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let release = root.join("muxloomd-release");
        fs::write(&release, b"#!/bin/sh\nprintf 'companion %s\\n' \"$1\"\n").unwrap();
        let digest = sha256_file(&release).unwrap();
        let url = format!("file://{}", release.display());
        let script = remote_bootstrap_script("muxloomd-absent", &[]);

        let start = |actions: &str| -> Vec<String> {
            let mut child = Command::new("sh")
                .arg("-c")
                .arg(&script)
                .env("HOME", &home)
                .env("XDG_DATA_HOME", home.join(".local/share"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(actions.as_bytes())
                .unwrap();
            let output = StdBufReader::new(child.stdout.take().unwrap())
                .lines()
                .map_while(Result::ok)
                .collect();
            let _ = child.wait();
            output
        };

        // A digest that does not match what landed leaves nothing installed and
        // hands the turn back to the controller.
        let lines = start(&format!("PULL {url} {}\n", "ab".repeat(32)));
        assert_eq!(
            lines.first().unwrap().split(' ').next(),
            Some(BOOTSTRAP_MARKER)
        );
        assert!(lines[0].contains("NEED"), "{lines:?}");
        assert_eq!(
            lines.get(1).map(String::as_str),
            Some(format!("{BOOTSTRAP_MARKER} PULLFAILED checksum mismatch").as_str()),
            "{lines:?}"
        );
        assert!(!home.join(".local/share/muxloom/bin/muxloomd").exists());

        // The same failed pull, then the push it falls back to: one connection,
        // both attempts, and the companion running at the end of it.
        let payload = b"#!/bin/sh\nprintf 'pushed %s\\n' \"$1\"\n";
        let lines = start(&format!(
            "PULL {url} {}\nINSTALL {}\n{}",
            "ab".repeat(32),
            payload.len(),
            String::from_utf8_lossy(payload)
        ));
        assert_eq!(
            lines.get(2).map(String::as_str),
            Some(format!("{BOOTSTRAP_MARKER} INSTALLED").as_str()),
            "{lines:?}"
        );
        assert_eq!(
            lines.get(3).map(String::as_str),
            Some("pushed bridge"),
            "{lines:?}"
        );

        // And the pull that does match: the target installs it itself and execs
        // straight into the companion.
        let lines = start(&format!("PULL {url} {digest}\n"));
        assert_eq!(
            lines.get(1).map(String::as_str),
            Some(format!("{BOOTSTRAP_MARKER} PULLED").as_str()),
            "{lines:?}"
        );
        assert_eq!(
            lines.get(2).map(String::as_str),
            Some("companion bridge"),
            "{lines:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// A target that already runs a companion this controller holds is
    /// reachable without the release being consulted: the lookup is only there
    /// to find something to deploy, and there is nothing to deploy. Asking
    /// first is what parked every launch behind an unreachable GitHub for the
    /// whole retry budget of a checksum request.
    #[cfg(unix)]
    #[test]
    fn a_target_on_the_companion_this_machine_caches_is_reached_without_github() {
        use std::net::TcpListener;

        struct Environment {
            name: &'static str,
            previous: Option<std::ffi::OsString>,
        }
        impl Environment {
            fn set(name: &'static str, value: &std::ffi::OsStr) -> Self {
                let previous = env::var_os(name);
                // SAFETY: this suite runs one test at a time, and the value is
                // put back by the guard before the next one starts.
                unsafe { env::set_var(name, value) };
                Self { name, previous }
            }
        }
        impl Drop for Environment {
            fn drop(&mut self) {
                // SAFETY: as above.
                match &self.previous {
                    Some(value) => unsafe { env::set_var(self.name, value) },
                    None => unsafe { env::remove_var(self.name) },
                }
            }
        }

        let root = env::temp_dir().join(format!(
            "muxloom-cached-companion-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let environment = Environment::set("MUXLOOM_CACHE_DIR", root.as_os_str());
        // The path the downloader would fall back to, reached through the code
        // under test rather than spelled out: a nightly reads its own cache
        // directory, and a test build does not.
        let cached = cached_companion_path("x86_64-unknown-linux-musl", "muxloomd");
        fs::create_dir_all(cached.parent().unwrap()).unwrap();
        fs::write(&cached, b"the companion the target already runs").unwrap();
        let digest = sha256_file(&cached).unwrap();

        // Every release lookup goes through this proxy. Nothing may arrive:
        // an accepted connection is the controller asking GitHub a question it
        // did not need answered.
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let options = BridgeOptions {
            download_environment: vec![(
                "HTTPS_PROXY".into(),
                format!("http://{}", proxy.local_addr().unwrap()),
            )],
            ..BridgeOptions::default()
        };

        let mut child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let status = format!(
            "{BOOTSTRAP_MARKER} HAVE Linux x86_64 {digest} 0.5.5 {}\n",
            crate::daemon::current_generation()
        );
        let reader = std::io::Cursor::new(status.into_bytes());
        let mut writer = Vec::new();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = negotiate_remote_companion(
                "SEED_DEBUG",
                &options,
                &mut child,
                reader,
                &mut writer,
                None,
                &mut |_| {},
            );
            let _ = child.kill();
            let _ = child.wait();
            let _ = sender.send((result, writer));
        });

        let (result, written) = receiver.recv_timeout(Duration::from_secs(5)).expect(
            "the controller went looking for a release before using the companion it already held",
        );
        assert!(result.unwrap().0.is_none());
        assert_eq!(String::from_utf8(written).unwrap(), "USE\n");
        assert!(
            proxy.accept().is_err(),
            "the controller opened a connection to the release"
        );
        drop(environment);
        let _ = fs::remove_dir_all(&root);
    }

    /// A target that is not behind this controller already runs a build at
    /// least as new, and this controller may hold no copy of it. Pushing the
    /// copy it does hold would move the machine backwards — the fleet-wide
    /// version of the rule that a working tree is never deployed anywhere.
    #[cfg(unix)]
    #[test]
    fn a_target_this_controller_is_not_ahead_of_is_left_in_place() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let asset = env::temp_dir().join(format!(
            "muxloomd-other-build-{}-{nonce}",
            std::process::id()
        ));
        fs::write(&asset, b"a companion this controller holds").unwrap();
        let options = BridgeOptions {
            bootstrap_binary: asset.display().to_string(),
            ..BridgeOptions::default()
        };

        let mut child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // A counted height far above this build's: it is ahead, not behind,
        // and nothing this controller holds can bring it forward.
        let status = format!(
            "{BOOTSTRAP_MARKER} HAVE Linux x86_64 {} {version} {version}:protocol-1:abcdef0:999:theirs\n",
            "ab".repeat(32),
            version = env!("CARGO_PKG_VERSION"),
        );
        let reader = std::io::Cursor::new(status.into_bytes());
        let mut writer = Vec::new();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = negotiate_remote_companion(
                "SEED_DEBUG",
                &options,
                &mut child,
                reader,
                &mut writer,
                None,
                &mut |_| {},
            );
            let _ = child.kill();
            let _ = child.wait();
            let _ = sender.send((result, writer));
        });

        let (result, written) = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the controller tried to deploy over a target that is not behind it");
        assert_eq!(String::from_utf8(written).unwrap(), "USE\n");
        let notice = result
            .unwrap()
            .0
            .expect("a target left alone should be reported");
        assert!(notice.contains("not older"), "{notice}");
        let _ = fs::remove_file(&asset);
    }

    #[cfg(feature = "controller")]
    #[test]
    fn a_release_lookup_that_gates_a_connection_is_bounded_to_seconds() {
        use std::net::TcpListener;

        // A server that accepts the connection and says nothing: this is what
        // a filtered route to GitHub looks like from here. The lookup must
        // give up in its own deadline rather than wait out a chat request's
        // retry budget.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/muxloomd-x86_64-unknown-linux-musl.sha256",
            listener.local_addr().unwrap()
        );
        let started = Instant::now();
        let result = crate::http::fetch_text_bounded(&url, &[], 1);
        let elapsed = started.elapsed();
        assert!(result.is_err());
        assert!(
            elapsed < Duration::from_secs(6),
            "the lookup took {elapsed:?}"
        );
    }

    /// One remote that accepts the connection and then says nothing used to
    /// wedge the machine forever. Everything before the framed handshake is a
    /// line on a pipe, and the bridge's only timeout starts after it: a hung
    /// home directory, a broken login rc or a stalled `protocol-version` left
    /// that first status line blocked for good, the per-target connect lock
    /// held, and every later scan, launch and attach for that machine queued
    /// behind it with no error to show the user.
    #[cfg(unix)]
    #[test]
    fn a_remote_that_never_answers_the_bootstrap_ends_in_an_error_not_a_wedge() {
        use std::os::unix::fs::PermissionsExt;

        struct PathGuard {
            previous: std::ffi::OsString,
        }
        impl Drop for PathGuard {
            fn drop(&mut self) {
                // SAFETY: this suite runs one test at a time, and the value is
                // put back by the guard before the next one starts.
                unsafe { env::set_var("PATH", &self.previous) };
            }
        }

        let root = env::temp_dir().join(format!(
            "muxloom-hung-bootstrap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        // `ssh` here accepts the connection and then says nothing: what a
        // remote whose login shell never starts looks like from this side. It
        // waits out the test process rather than a fixed sleep, so a run that
        // fails here leaves nothing behind.
        let stub = root.join("ssh");
        fs::write(
            &stub,
            "#!/bin/sh\n\
             printf 'the login shell never answered\\n' >&2\n\
             while kill -0 \"$PPID\" 2>/dev/null; do sleep 1; done\n",
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let previous_path = env::var_os("PATH").unwrap_or_default();
        let mut prefixed = root.clone().into_os_string();
        prefixed.push(":");
        prefixed.push(&previous_path);
        // SAFETY: as above.
        unsafe { env::set_var("PATH", &prefixed) };
        let guard = PathGuard {
            previous: previous_path,
        };

        let options = BridgeOptions {
            connect_timeout_secs: 1,
            ..BridgeOptions::default()
        };
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = BridgeConnection::connect_ssh_with_progress("hung", &options, |_| {})
                .map(|(connection, notice)| {
                    connection.state.shutdown();
                    notice
                })
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(result);
        });

        let outcome = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the bootstrap never came back: one silent remote wedged the connection");
        drop(guard);
        let _ = fs::remove_dir_all(&root);

        let error = outcome.expect_err("a remote that said nothing was taken for a live bridge");
        assert!(
            error.contains("hung"),
            "the error must name the machine: {error}"
        );
        assert!(
            error.contains("first status line"),
            "the error must name the phase that never answered: {error}"
        );
    }

    /// A stub `ssh` on `PATH` for the wiring tests: the script is what the
    /// connect path runs instead of ssh. Dropping the guard puts `PATH` back
    /// and takes the directory away, including the fixture files it held.
    #[cfg(unix)]
    struct StubSsh {
        root: PathBuf,
        previous: std::ffi::OsString,
    }

    #[cfg(unix)]
    impl StubSsh {
        fn install(tag: &str, script: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let root = env::temp_dir().join(format!(
                "muxloom-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::create_dir_all(&root).unwrap();
            let stub = root.join("ssh");
            fs::write(&stub, script).unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
            let previous = env::var_os("PATH").unwrap_or_default();
            let mut prefixed = root.clone().into_os_string();
            prefixed.push(":");
            prefixed.push(&previous);
            // SAFETY: this suite runs one test at a time, and the value is put
            // back by the guard before the next one starts.
            unsafe { env::set_var("PATH", &prefixed) };
            Self { root, previous }
        }
    }

    #[cfg(unix)]
    impl Drop for StubSsh {
        fn drop(&mut self) {
            // SAFETY: as above.
            unsafe { env::set_var("PATH", &self.previous) };
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// One attempt at the connect path against the stub remote, on a worker
    /// thread so a wedge shows up as the test's own deadline rather than as a
    /// hung suite.
    #[cfg(unix)]
    fn connect_once(alias: &str, options: &BridgeOptions) -> Result<Option<String>, String> {
        let options = options.clone();
        let target = alias.to_string();
        let worker = target.clone();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let result = BridgeConnection::connect_ssh_with_progress(&worker, &options, |_| {})
                .map(|(connection, notice)| {
                    connection.state.shutdown();
                    notice
                })
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(result);
        });
        receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| {
                panic!(
                    "the connect to {target} never came back: one bootstrap that stopped answering \
                 wedged the connect thread"
                )
            })
    }

    /// Run the connect path against the stub remote, retrying only the case
    /// where the stub itself lost the test build's half-second bootstrap
    /// deadline before it had printed a status line.
    ///
    /// The stub is a shell script on a machine the suite does not own, so a
    /// loaded run can miss that deadline; the read guard then reports exactly
    /// the phase it was waiting for. That is the guard doing its job, not the
    /// wedge these tests are about. Such a start is retried until the budget
    /// is spent, because on a machine shared with a build a single half-second
    /// deadline can be missed more than once; every other outcome, including a
    /// connect that never returns at all, is passed straight back.
    #[cfg(unix)]
    fn connect_against_stub(
        alias: &str,
        options: &BridgeOptions,
    ) -> Result<Option<String>, String> {
        let budget = Instant::now() + Duration::from_secs(8);
        loop {
            match connect_once(alias, options) {
                Err(error) if error.contains("first status line") => {
                    if Instant::now() >= budget {
                        return Err(error);
                    }
                }
                result => return result,
            }
        }
    }

    /// A remote that answers `NEED` and then stops draining its stdin used to
    /// wedge the machine exactly as the silent bootstrap did: the push is a
    /// bare `write_all` on a pipe, so once the pipe fills the connect thread -
    /// and the per-target connect lock it holds - never comes back, and the
    /// target is unreachable with no error to show for it. The companion is up
    /// to ~10 MB, so the push has to be given up on for stalling, not for
    /// being large.
    #[cfg(unix)]
    #[test]
    fn a_remote_that_stops_reading_the_companion_push_ends_in_an_error_not_a_wedge() {
        let ssh = StubSsh::install(
            "push-stall",
            "#!/bin/sh\n\
             printf '__MUXLOOM_BOOTSTRAP__ NEED Linux x86_64\\n'\n\
             while kill -0 \"$PPID\" 2>/dev/null; do sleep 1 < /dev/null; done\n",
        );

        // Far more than any pipe will hold, so an unbounded write_all parks
        // for good instead of finishing.
        let asset = ssh.root.join("muxloomd-push-stall");
        let contents = vec![7u8; 512 * 1024];
        fs::write(&asset, &contents).unwrap();
        let options = BridgeOptions {
            bootstrap_binary: asset.display().to_string(),
            // No route to the release: the checksum lookup fails fast and the
            // bytes go down this pipe, which is the path under test.
            download_environment: vec![("HTTPS_PROXY".into(), "http://127.0.0.1:1".into())],
            connect_timeout_secs: 1,
            ..BridgeOptions::default()
        };
        let error = connect_against_stub("stuck", &options)
            .expect_err("a remote that stopped reading was taken for a live bridge");
        assert!(
            error.contains("stuck"),
            "the error must name the machine: {error}"
        );
        assert!(
            error.contains("stalled"),
            "the error must say that the push stalled: {error}"
        );
        assert!(
            error.contains(&contents.len().to_string()),
            "the error must say how many of how many bytes went: {error}"
        );
    }

    /// The stall guard's only sign of life is the byte count the writer
    /// publishes, and it publishes once `write_all` of a whole chunk returns.
    /// On the bootstrap's pipe that is not until the remote has drained the
    /// whole chunk — so a chunk the size of the read buffer makes any link
    /// slower than one chunk per stall deadline look dead, and a push that was
    /// making progress is aborted. The sink below holds the contract a
    /// blocking pipe gives: `write` returns the full count only once the whole
    /// buffer was taken, never a short count, and takes as long as those bytes
    /// need at the link's rate.
    #[cfg(unix)]
    #[test]
    fn a_slow_but_working_companion_push_is_not_taken_for_a_stall() {
        const LINK_BYTES_PER_SECOND: u64 = 32 * 1024;
        const ASSET_BYTES: usize = 32 * 1024;

        struct BlockingSink {
            accepted: Vec<usize>,
        }

        impl Write for BlockingSink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                thread::sleep(Duration::from_micros(
                    (buf.len() as u64).saturating_mul(1_000_000) / LINK_BYTES_PER_SECOND,
                ));
                self.accepted.push(buf.len());
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let asset =
            env::temp_dir().join(format!("muxloomd-slow-push-{}-{nonce}", std::process::id()));
        let contents = vec![7u8; ASSET_BYTES];
        fs::write(&asset, &contents).unwrap();
        let mut file = fs::File::open(&asset).unwrap();
        // Only here so a failed guard has the bootstrap it would kill in
        // production; the sink stands in for the pipe the writer would own.
        let mut bootstrap = Command::new("sleep")
            .arg("10")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut sink = BlockingSink {
            accepted: Vec::new(),
        };
        let mut updates = Vec::new();
        let result = push_companion_file(
            "slow-link",
            &mut bootstrap,
            &mut sink,
            &mut file,
            contents.len() as u64,
            None,
            &mut |progress| updates.push(progress),
        );
        let _ = bootstrap.kill();
        let _ = bootstrap.wait();
        let _ = fs::remove_file(&asset);

        result.expect("a slow but working link must not be aborted as stalled");
        assert_eq!(sink.accepted.iter().sum::<usize>(), contents.len());
        assert_eq!(updates.first().unwrap().completed, 0);
        assert_eq!(updates.last().unwrap().completed, contents.len() as u64);
        // The defect is that the count moves only once a whole chunk is gone,
        // so the guard has nothing to tell a working link from a dead one.
        assert!(
            updates
                .iter()
                .any(|update| update.completed > 0 && update.completed < contents.len() as u64),
            "progress must be visible while the push is still running, not only at the end: {:?}",
            updates
                .iter()
                .map(|update| update.completed)
                .collect::<Vec<_>>()
        );
    }

    /// Making progress visible more often must not blunt the guard: a remote
    /// that accepted the push and then stopped draining its pipe still ends in
    /// the stall error rather than a wedge, and the child that held the read
    /// end is killed so the writer parked on the pipe can come back.
    #[cfg(unix)]
    #[test]
    fn a_companion_push_nobody_drains_still_stalls_and_kills_the_bootstrap() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let asset =
            env::temp_dir().join(format!("muxloomd-dead-push-{}-{nonce}", std::process::id()));
        let contents = vec![7u8; 256 * 1024];
        fs::write(&asset, &contents).unwrap();
        let mut file = fs::File::open(&asset).unwrap();
        // `sleep` takes the pipe's read end as its stdin and never drains it.
        // Killing it is what closes the pipe, so the writer parked in
        // `write_all` can come back and the guard's error is really returned.
        let mut bootstrap = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = bootstrap.stdin.take().unwrap();
        let started = Instant::now();
        let error = push_companion_file(
            "unread",
            &mut bootstrap,
            &mut stdin,
            &mut file,
            contents.len() as u64,
            None,
            &mut |_| {},
        )
        .expect_err("a remote that stopped draining its stdin was taken for a live one");
        let elapsed = started.elapsed();
        let _ = fs::remove_file(&asset);

        assert!(
            format!("{error:#}").contains("stalled"),
            "the guard must still call a pipe nobody drains stalled: {error:#}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the guard must fire on its own deadline, not when something else closes the pipe: \
             {elapsed:?}"
        );
        // A child that outlives the error means the guard did not close the
        // pipe the writer is parked on.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match bootstrap.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    panic!("the bootstrap holding the unread pipe outlived the stall error")
                }
                Err(error) => panic!("the bootstrap could not be reaped: {error}"),
            }
        }
        drop(stdin);
    }

    /// The other unbounded wait on the failure path: a bootstrap that closes
    /// stdout but keeps running. The status read sees EOF at once and the old
    /// `child.wait()` then sits on a process that has already said it will
    /// never report status, holding the connect thread for good.
    #[cfg(unix)]
    #[test]
    fn a_bootstrap_that_closes_its_output_but_keeps_running_ends_in_an_error_not_a_wedge() {
        let _ssh = StubSsh::install(
            "bootstrap-lingers",
            "#!/bin/sh\n\
             exec 1>&-\n\
             while kill -0 \"$PPID\" 2>/dev/null; do sleep 1 < /dev/null; done\n",
        );
        let options = BridgeOptions {
            connect_timeout_secs: 1,
            ..BridgeOptions::default()
        };
        let error = connect_against_stub("lingering", &options)
            .expect_err("a bootstrap that stopped talking was taken for a live bridge");
        assert!(
            error.contains("lingering"),
            "the error must name the machine: {error}"
        );
        assert!(
            error.contains("did not exit"),
            "the error must say why it was given up on: {error}"
        );
    }

    #[test]
    fn the_controller_reads_every_answer_a_pull_can_come_back_with() {
        let digest = "ab".repeat(32);
        let exchange = |answer: &str| {
            let reader = std::io::Cursor::new(answer.to_string());
            let mut writer = Vec::new();
            let result = exchange_companion_pull(
                "gpu",
                "https://example.invalid/muxloomd-linux",
                &digest,
                "x86_64-unknown-linux-musl",
                reader,
                &mut writer,
                None,
                &mut |_| {},
            );
            (result, String::from_utf8(writer).unwrap())
        };

        let (pulled, sent) = exchange(&format!("{BOOTSTRAP_MARKER} PULLED\n"));
        assert_eq!(
            sent,
            format!("PULL https://example.invalid/muxloomd-linux {digest}\n")
        );
        assert!(
            pulled
                .unwrap()
                .0
                .is_some_and(|notice| notice.contains("gpu"))
        );

        // A target with no route says so, and the caller pushes instead.
        let (refused, _) = exchange(&format!("{BOOTSTRAP_MARKER} PULLFAILED download failed\n"));
        assert_eq!(refused.unwrap().0, None);

        // Anything else means the stream no longer says what we think it says,
        // and pushing megabytes into it would be worse than stopping.
        let (confused, _) = exchange("something else\n");
        assert!(
            confused
                .unwrap_err()
                .to_string()
                .contains("invalid bootstrap pull response")
        );
        let (closed, _) = exchange("");
        assert!(closed.unwrap_err().to_string().contains("closed while"));
    }

    #[test]
    fn github_companion_checksums_are_strictly_validated() {
        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_sha256_checksum(&format!("{digest}  muxloomd-linux\n")).unwrap(),
            digest
        );
        assert!(parse_sha256_checksum("not-a-checksum").is_err());
        assert!(parse_sha256_checksum("").is_err());
    }

    #[test]
    fn companion_deployment_reports_uploaded_bytes() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let asset = env::temp_dir().join(format!(
            "muxloomd-progress-{}-{}",
            std::process::id(),
            nonce
        ));
        let contents = vec![7u8; 128 * 1024 + 3];
        fs::write(&asset, &contents).unwrap();
        let reader = std::io::Cursor::new(format!("{BOOTSTRAP_MARKER} INSTALLED\n"));
        let mut writer = Vec::new();
        let mut updates = Vec::new();
        // No route to the release: the checksum lookup fails, so the bytes go
        // down the pipe exactly as they always have.
        let options = BridgeOptions {
            download_environment: vec![("HTTPS_PROXY".into(), "http://127.0.0.1:1".into())],
            ..BridgeOptions::default()
        };
        // The push is handed the bootstrap it may have to stop if the writer
        // stalls. An in-memory sink never stalls, so this process only fills
        // the parameter; it is reaped below.
        let mut bootstrap = if cfg!(windows) {
            Command::new("cmd").args(["/C", "exit"]).spawn()
        } else {
            Command::new("true").spawn()
        }
        .unwrap();
        let notice = deploy_remote_companion(
            "gpu",
            &options,
            &asset,
            "deployed test companion",
            "Linux",
            "x86_64",
            &mut bootstrap,
            reader,
            &mut writer,
            None,
            &mut |progress| updates.push(progress),
        )
        .unwrap()
        .0;
        let _ = bootstrap.kill();
        let _ = bootstrap.wait();
        fs::remove_file(asset).unwrap();

        assert_eq!(notice.as_deref(), Some("deployed test companion"));
        assert!(writer.starts_with(format!("INSTALL {}\n", contents.len()).as_bytes()));
        assert!(writer.ends_with(&contents));
        assert_eq!(updates.first().unwrap().completed, 0);
        assert_eq!(updates.last().unwrap().completed, contents.len() as u64);
        assert_eq!(updates.last().unwrap().total, Some(contents.len() as u64));
    }

    /// A controller built in one cargo profile must find the companion built
    /// in the other, and a controller that finds none anywhere must say where
    /// it looked. The old search knew two directories and then handed the bare
    /// name to `PATH`, so a built controller on a machine with no installed
    /// muxloomd got `No such file or directory` — and with every session call
    /// going through the bridge, that machine left the fleet.
    #[test]
    fn a_missing_companion_names_every_place_it_was_looked_for() {
        let root = env::temp_dir().join(format!(
            "muxloom-companion-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let workspace = root.join("workspace");
        // Joined a component at a time rather than as `target/debug`: the
        // search builds the sibling profile out of an ancestor called
        // `target`, so on a platform whose separator is not `/` a fixture
        // written with one still compares equal as a path - `PathBuf` reads
        // both separators - while the text below, which is what a person
        // actually gets handed, does not.
        let debug = workspace.join("target").join("debug");
        let release = workspace.join("target").join("release");
        let home = root.join("home");
        fs::create_dir_all(&debug).unwrap();
        fs::create_dir_all(&release).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let controller = debug.join(format!("muxloom{}", env::consts::EXE_SUFFIX));
        fs::write(&controller, b"controller").unwrap();
        let name = companion_name();
        let stash = home.join(".local/state/muxloom/bin");
        let look = || {
            local_companion_in(
                local_companion_places(Some(&controller), Some(&home), None, Some(&stash)),
                Some(std::ffi::OsStr::new("")),
                Some(&stash),
            )
        };

        // Nothing anywhere: the answer is the list of places, and it names the
        // sibling profile and both install roots rather than only the two
        // directories the old search knew.
        let places = look().unwrap_err();
        assert!(places.contains(&debug.join(&name)));
        assert!(places.contains(&release.join(&name)));
        assert!(places.contains(&home.join(".local/share/muxloom/bin").join(&name)));
        assert!(places.contains(&home.join(".local/bin").join(&name)));
        assert!(places.contains(&stash.join(&name)));
        let said = no_local_companion(&places);
        // Every place, and each of them as the search itself spelled it: a
        // path the test writes out again by hand is a second spelling that
        // can drift from the first without anything being wrong with the
        // message a person is handed.
        for place in &places {
            assert!(
                said.contains(&place.display().to_string()),
                "{place:?} was looked in but goes unnamed in {said:?}"
            );
        }
        assert!(said.contains("PATH"));
        assert!(!said.contains("No such file"));

        // A companion built in the other profile is the same tree's companion.
        fs::write(release.join(&name), b"companion").unwrap();
        assert_eq!(look().unwrap(), release.join(&name));

        // One beside the controller outranks it.
        fs::write(debug.join(&name), b"companion").unwrap();
        assert_eq!(look().unwrap(), debug.join(&name));

        // The daemon's own stash is a companion, under the only name it is
        // ever called. This is what G3HMW had and what the search could not
        // see: one file, put there by `stash_executable`, named after the
        // generation it is.
        fs::remove_file(debug.join(&name)).unwrap();
        fs::remove_file(release.join(&name)).unwrap();
        fs::create_dir_all(&stash).unwrap();
        let stashed = stash.join("muxloomd-0-5-5-protocol-1-local-local-26328504-1788085320580");
        fs::write(&stashed, b"companion").unwrap();
        assert_eq!(look().unwrap(), stashed);

        // But only in the stash. The same shape beside the controller is a
        // cross-build for another machine — `muxloomd-{triple}`, which this
        // very file downloads and parks there — and spawning one of those is
        // an exec format error dressed up as a fix.
        fs::write(debug.join("muxloomd-aarch64-unknown-linux-gnu"), b"foreign").unwrap();
        fs::write(release.join("muxloomd-x86_64-pc-windows-msvc"), b"foreign").unwrap();
        assert_eq!(look().unwrap(), stashed);

        // A literal name anywhere outranks it: the stash is found by shape
        // rather than by name, so anything installed deliberately wins.
        fs::write(release.join(&name), b"companion").unwrap();
        assert_eq!(look().unwrap(), release.join(&name));
        fs::remove_file(release.join(&name)).unwrap();

        // A stash holding nothing of that shape is not a companion, and the
        // failure goes back to naming every place rather than guessing.
        fs::remove_file(&stashed).unwrap();
        fs::write(stash.join("muxloomd.pid"), b"1234").unwrap();
        assert!(look().is_err());

        // And with nothing on disk, a `muxloomd` on PATH is still taken — but
        // as the path it was found at, so a later failure can name it.
        let on_path = home.join(".local/bin");
        fs::write(on_path.join(&name), b"companion").unwrap();
        assert_eq!(
            local_companion_in(
                local_companion_places(Some(&controller), None, None, None),
                Some(on_path.as_os_str()),
                None,
            )
            .unwrap(),
            on_path.join(&name)
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// The search has to look where the daemon actually stashes, and the two
    /// read the environment in separate files. Nothing would fail loudly if
    /// they drifted: the controller would simply look in a directory nobody
    /// writes to and report an honest, useless list of places.
    #[cfg(unix)]
    #[test]
    fn the_stash_the_search_looks_in_is_the_one_the_daemon_writes_to() {
        let daemon = crate::daemon::DaemonPaths::discover().unwrap();
        assert_eq!(daemon_stash().unwrap(), daemon.bin);
    }

    /// The home variables for one test, put back when it ends.
    struct HomeEnvironment {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl HomeEnvironment {
        fn clearing(names: &[&'static str]) -> Self {
            let saved = names
                .iter()
                .map(|name| (*name, env::var_os(name)))
                .collect();
            // SAFETY: this suite runs one test at a time, and the guard puts
            // every value back before the next test can look.
            unsafe {
                for name in names {
                    env::remove_var(name);
                }
            }
            Self { saved }
        }

        fn set(&self, name: &str, value: impl AsRef<std::ffi::OsStr>) {
            // SAFETY: as above.
            unsafe { env::set_var(name, value) };
        }
    }

    impl Drop for HomeEnvironment {
        fn drop(&mut self) {
            // SAFETY: as above.
            unsafe {
                for (name, value) in &self.saved {
                    match value {
                        Some(value) => env::set_var(name, value),
                        None => env::remove_var(name),
                    }
                }
            }
        }
    }

    #[test]
    fn a_missing_home_keeps_the_companion_search_out_of_the_launch_directory() {
        let environment = HomeEnvironment::clearing(&[
            "HOME",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "MUXLOOM_CACHE_DIR",
            "XDG_CACHE_HOME",
            "LOCALAPPDATA",
            "MUXLOOMD_STATE_DIR",
            "XDG_STATE_HOME",
        ]);

        // No home: a `~/...` stays as written, and the cache falls back to
        // the temp directory instead of becoming `.cache` in the directory
        // the controller happened to start in.
        assert_eq!(
            expand_local_tilde("~/companions"),
            PathBuf::from("~/companions")
        );
        assert_eq!(
            companion_cache_root(),
            env::temp_dir().join("muxloom-cache/companions")
        );
        assert_eq!(daemon_stash(), None);

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let profile = env::temp_dir().join(format!(
            "muxloom-companion-home-{}-{nonce}",
            std::process::id()
        ));
        environment.set("USERPROFILE", &profile);
        assert_eq!(
            expand_local_tilde("~/companions"),
            profile.join("companions")
        );
        assert_eq!(
            companion_cache_root(),
            profile.join(".cache/muxloom/companions")
        );
        assert_eq!(
            daemon_stash(),
            Some(profile.join(".local/state/muxloom/bin"))
        );
    }

    #[test]
    fn frame_writer_prioritizes_interactive_pty_and_directory_frames_over_bulk_transfers() {
        let writer = FrameWriter::default();

        // Queue 10 bulk file-upload data frames first.
        for idx in 0..10u64 {
            writer
                .send(Frame::new(
                    FrameKind::Data,
                    stream::FILE_BASE + 1,
                    idx,
                    vec![b'B'; 64],
                ))
                .unwrap();
        }
        // Now queue an interactive PTY keystroke and an interactive ListDirectory RPC.
        writer
            .send(Frame::new(
                FrameKind::Data,
                stream::PTY_BASE,
                100,
                b"ls\r".to_vec(),
            ))
            .unwrap();
        writer
            .send_priority(
                Frame::json(
                    FrameKind::Request,
                    0,
                    101,
                    &DaemonRequest::ListDirectory {
                        path: "/workspace".into(),
                    },
                )
                .unwrap(),
                true,
            )
            .unwrap();

        // Both interactive frames MUST jump straight ahead of the 10 queued bulk frames!
        let first = writer.next_frame().unwrap();
        assert_eq!(first.request_id, 100);
        assert_eq!(first.stream_id, stream::PTY_BASE);

        let second = writer.next_frame().unwrap();
        assert_eq!(second.request_id, 101);
        assert_eq!(second.kind, FrameKind::Request);

        // And fair 8:1 anti-starvation ensures bulk still drains even under a flood of high frames.
        for idx in 200..212u64 {
            writer
                .send(Frame::new(
                    FrameKind::Data,
                    stream::PTY_BASE,
                    idx,
                    b"x".to_vec(),
                ))
                .unwrap();
        }
        let mut drained_ids = Vec::new();
        for _ in 0..9 {
            drained_ids.push(writer.next_frame().unwrap().request_id);
        }
        assert!(
            drained_ids.contains(&0),
            "bulk queue must receive a fair slot after 8 consecutive high-priority frames: {drained_ids:?}"
        );
    }
}
