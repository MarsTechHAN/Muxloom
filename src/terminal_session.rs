use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    activity::{Activity, ActivityTracker, now_ms},
    bridge::{BridgePool, BridgeStream},
    debug,
    model::{Target, Transport},
    runtime::{
        SSH_CONNECTION_ATTEMPTS_OPTION, SSH_CONTROL_PERSIST_OPTION, SSH_SERVER_ALIVE_COUNT_OPTION,
        SSH_SERVER_ALIVE_INTERVAL_OPTION, is_managed_session_id, ssh_control_path,
    },
};

enum TerminalEvent {
    Output(Vec<u8>),
    Closed,
}

/// Rows of rendered scrollback the embedded emulator retains. Scrolling reads
/// from this buffer so back-scroll shows the emulator's actual lines instead of
/// linearizing the raw output log, which mangles live-redrawing TUIs. vt100
/// grows the buffer lazily, so this cap only bounds a long-lived session.
const SCROLLBACK_LINES: usize = 100_000;

/// How much of what a session has queued up one drain may take in.
///
/// Draining runs those bytes through this session's emulator, and it happens
/// on the thread that draws - for the session being watched, the one being
/// dialled, and every cached one, on every frame. Left unbounded it is however
/// long the agent behind it goes on talking: a build's output, a file dumped to
/// the terminal, a log tailed. The window stops answering the keyboard for all
/// of it, and the reason is a session nobody is even looking at.
///
/// Nothing is dropped - what does not fit is read on the next frame - and at a
/// 30 Hz redraw this still takes in several megabytes a second, far more than
/// an agent sustains. So a session is only ever behind for the length of a
/// burst, and the burst is watched scrolling past rather than waited out.
const DRAIN_BUDGET: usize = 256 * 1024;

/// Maximum bytes buffered while waiting for a Synchronized Output (`?2026l`)
/// closing marker before flushing to keep rendering responsive.
const SYNC_OUTPUT_MAX_BYTES: usize = 512 * 1024;
/// Maximum time an unclosed `?2026h` synchronized-output block may hold back
/// display updates before flushing automatically.
const SYNC_OUTPUT_TIMEOUT: Duration = Duration::from_millis(120);
/// Cap on cell count allocated by `buffered_rows` when expanding a transient
/// replay parser to avoid multi-gigabyte allocations on wide/deep histories.
#[cfg(any(unix, test))]
const MAX_REPLAY_CELLS: usize = 4_000_000;

/// Rows of rendered scrollback to ask the daemon for when attaching.
///
/// Replaying the tail of a session's raw output repaints the screen but is a
/// poor source of history: a redraw-heavy agent can spend a whole window of it
/// on frames that commit only a handful of transcript lines, which left a fresh
/// attach with less than a screenful to page through. The daemon renders these
/// rows from the session's full log instead, so scrolling starts out deep.
pub(crate) const SCROLLBACK_SEED_ROWS: usize = 2_000;

/// Rows a seed may carry at most, whatever a client asks for. Bounds both the
/// daemon's transient emulator and the bytes an attach puts on the wire.
#[cfg(test)]
pub(crate) const SCROLLBACK_SEED_ROWS_LIMIT: usize = 5_000;

pub struct TerminalSession {
    parser: vt100::Parser,
    inline: InlineScrollback,
    activity: ActivityTracker,
    sync_pending: Vec<u8>,
    sync_tail: Vec<u8>,
    sync_started_at: Option<Instant>,
    initial_seed_pending: bool,
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<Box<dyn Write + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    events: Option<mpsc::Receiver<TerminalEvent>>,
    daemon: Option<DaemonTerminal>,
    closed: bool,
    width: u16,
    height: u16,
    /// Monotonic counter incremented on every resize/refresh so a delayed
    /// refresh restore never overwrites a newer user resize.
    resize_seq: Arc<AtomicU64>,
}

struct DaemonTerminal {
    stream: BridgeStream,
    bridges: BridgePool,
    target: Target,
    session_id: String,
}

impl TerminalSession {
    pub fn attach(target: &Target, session_id: &str, width: u16, height: u16) -> Result<Self> {
        if !is_managed_session_id(session_id) {
            bail!("refusing invalid Muxloom session id");
        }
        let width = width.max(20);
        let height = height.max(5);
        debug::log(
            "pty",
            format!(
                "attach start target={} session={session_id} size={width}x{height}; {}",
                target.id,
                debug::tty_state()
            ),
        );
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: height,
                cols: width,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open embedded PTY")?;

        let mut command = match &target.transport {
            Transport::Local => {
                let mut command = CommandBuilder::new("tmux");
                command.args([
                    "set-option",
                    "-t",
                    session_id,
                    "mouse",
                    "on",
                    ";",
                    "attach-session",
                    "-t",
                    session_id,
                ]);
                command
            }
            Transport::Ssh { alias } => {
                let mut command = CommandBuilder::new("ssh");
                let control_option = format!("ControlPath={}", ssh_control_path());
                let remote = format!(
                    "tmux set-option -t {session_id} mouse on \\; attach-session -t {session_id}"
                );
                command.args([
                    "-tt",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "ControlMaster=auto",
                    "-o",
                    SSH_CONTROL_PERSIST_OPTION,
                    "-o",
                    &control_option,
                    "-o",
                    SSH_SERVER_ALIVE_INTERVAL_OPTION,
                    "-o",
                    SSH_SERVER_ALIVE_COUNT_OPTION,
                    "-o",
                    SSH_CONNECTION_ATTEMPTS_OPTION,
                    alias,
                    &remote,
                ]);
                command
            }
        };
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "muxloom");

        let child = pair
            .slave
            .spawn_command(command)
            .context("failed to start embedded tmux client")?;
        debug::log(
            "pty",
            format!(
                "attach child spawned target={} session={session_id} child_pid={:?}; {}",
                target.id,
                child.process_id(),
                debug::tty_state()
            ),
        );
        drop(pair.slave);
        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = pair
            .master
            .take_writer()
            .context("failed to open PTY writer")?;
        let (event_tx, event_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut buffer = vec![0; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => {
                        debug::log("pty", "reader reached EOF");
                        let _ = event_tx.send(TerminalEvent::Closed);
                        break;
                    }
                    Err(error) => {
                        debug::log("pty", format!("reader failed: {error}"));
                        let _ = event_tx.send(TerminalEvent::Closed);
                        break;
                    }
                    Ok(read) => {
                        if event_tx
                            .send(TerminalEvent::Output(buffer[..read].to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        Ok(Self {
            parser: vt100::Parser::new(height, width, SCROLLBACK_LINES),
            inline: InlineScrollback::default(),
            activity: ActivityTracker::default(),
            sync_pending: Vec::new(),
            sync_tail: Vec::new(),
            sync_started_at: None,
            initial_seed_pending: false,
            master: Some(pair.master),
            writer: Some(writer),
            child: Some(child),
            events: Some(event_rx),
            daemon: None,
            closed: false,
            width,
            height,
            resize_seq: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn attach_daemon(
        bridges: BridgePool,
        target: &Target,
        session_id: &str,
        width: u16,
        height: u16,
    ) -> Result<Self> {
        if !crate::runtime::is_daemon_session_id(session_id) {
            bail!("refusing invalid muxloomd session id");
        }
        let width = width.max(20);
        let height = height.max(5);
        let stream = bridges.open_pty(
            target,
            session_id.into(),
            width,
            height,
            SCROLLBACK_SEED_ROWS,
        )?;
        Ok(Self {
            parser: vt100::Parser::new(height, width, SCROLLBACK_LINES),
            inline: InlineScrollback::default(),
            activity: ActivityTracker::default(),
            sync_pending: Vec::new(),
            sync_tail: Vec::new(),
            sync_started_at: None,
            initial_seed_pending: true,
            master: None,
            writer: None,
            child: None,
            events: None,
            daemon: Some(DaemonTerminal {
                stream,
                bridges,
                target: target.clone(),
                session_id: session_id.into(),
            }),
            closed: false,
            width,
            height,
            resize_seq: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Take in what the session has said since the last look, up to
    /// [`DRAIN_BUDGET`], and report whether anything arrived.
    pub fn drain(&mut self) -> bool {
        let mut changed = false;
        let mut taken = 0;
        let mut got_bytes = false;
        if self.daemon.is_some() {
            let timestamp = if self.initial_seed_pending {
                0
            } else {
                now_ms()
            };
            while taken < DRAIN_BUDGET {
                let Some(bytes) = self.daemon.as_mut().and_then(|d| d.stream.try_read()) else {
                    break;
                };
                taken += bytes.len();
                got_bytes = true;
                self.activity.process(&bytes, timestamp);
                if self.process_with_sync(&bytes) {
                    changed = true;
                }
            }
            if got_bytes && self.initial_seed_pending {
                self.initial_seed_pending = false;
            }
            if self
                .daemon
                .as_ref()
                .is_some_and(|daemon| daemon.stream.is_closed())
                && !self.closed
            {
                if !self.sync_tail.is_empty() {
                    let tail = std::mem::take(&mut self.sync_tail);
                    self.inline.process(&mut self.parser, &tail);
                }
                if !self.sync_pending.is_empty() {
                    let pending = std::mem::take(&mut self.sync_pending);
                    self.sync_started_at = None;
                    self.inline.process(&mut self.parser, &pending);
                }
                self.closed = true;
                changed = true;
            }
        } else if self.events.is_some() {
            while taken < DRAIN_BUDGET {
                let Ok(event) = self.events.as_ref().expect("checked above").try_recv() else {
                    break;
                };
                match event {
                    TerminalEvent::Output(bytes) => {
                        taken += bytes.len();
                        self.activity.process(&bytes, now_ms());
                        if self.process_with_sync(&bytes) {
                            changed = true;
                        }
                    }
                    TerminalEvent::Closed => {
                        if !self.sync_tail.is_empty() {
                            let tail = std::mem::take(&mut self.sync_tail);
                            self.inline.process(&mut self.parser, &tail);
                        }
                        if !self.sync_pending.is_empty() {
                            let pending = std::mem::take(&mut self.sync_pending);
                            self.sync_started_at = None;
                            self.inline.process(&mut self.parser, &pending);
                        }
                        self.closed = true;
                        changed = true;
                    }
                }
            }
        }
        if self.flush_expired_sync() {
            changed = true;
        }
        changed
    }

    /// Feed incoming PTY bytes while coalescing Synchronized Output
    /// (`CSI ? 2026 h` .. `CSI ? 2026 l`) blocks so full-screen TUIs never
    /// render half-painted frames, even when the marker straddles two reads.
    fn process_with_sync(&mut self, bytes: &[u8]) -> bool {
        const BSU: &[u8] = b"\x1b[?2026h";
        const ESU: &[u8] = b"\x1b[?2026l";

        if self.sync_pending.is_empty() {
            let owned;
            let slice = if self.sync_tail.is_empty() {
                bytes
            } else {
                owned = [self.sync_tail.as_slice(), bytes].concat();
                self.sync_tail.clear();
                owned.as_slice()
            };
            if let Some(start) = find_subslice(slice, BSU) {
                let mut rendered = false;
                if start > 0 {
                    self.inline.process(&mut self.parser, &slice[..start]);
                    rendered = true;
                }
                self.sync_pending.extend_from_slice(&slice[start..]);
                self.sync_started_at = Some(Instant::now());
                return self.try_flush_sync(ESU) || rendered;
            }
            let carry = trailing_prefix_len(slice, BSU);
            let ready = &slice[..slice.len() - carry];
            if carry > 0 {
                self.sync_tail
                    .extend_from_slice(&slice[slice.len() - carry..]);
            }
            if !ready.is_empty() {
                self.inline.process(&mut self.parser, ready);
                return true;
            }
            return false;
        }
        self.sync_pending.extend_from_slice(bytes);
        self.try_flush_sync(ESU)
    }

    fn try_flush_sync(&mut self, esu: &[u8]) -> bool {
        const BSU: &[u8] = b"\x1b[?2026h";
        if let Some(last_end) = rfind_subslice(&self.sync_pending, esu) {
            let end_pos = last_end + esu.len();
            let flush_until = find_subslice(&self.sync_pending[end_pos..], BSU)
                .map(|rel| end_pos + rel)
                .unwrap_or(self.sync_pending.len());
            let ready = self.sync_pending.drain(..flush_until).collect::<Vec<_>>();
            if self.sync_pending.is_empty() {
                self.sync_started_at = None;
                let carry = trailing_prefix_len(&ready, BSU);
                if carry > 0 {
                    self.inline
                        .process(&mut self.parser, &ready[..ready.len() - carry]);
                    self.sync_tail
                        .extend_from_slice(&ready[ready.len() - carry..]);
                    return ready.len() > carry;
                }
            } else {
                self.sync_started_at = Some(Instant::now());
            }
            self.inline.process(&mut self.parser, &ready);
            return true;
        }
        if self.sync_pending.len() >= SYNC_OUTPUT_MAX_BYTES {
            let pending = std::mem::take(&mut self.sync_pending);
            self.sync_started_at = None;
            self.inline.process(&mut self.parser, &pending);
            return true;
        }
        false
    }

    fn flush_expired_sync(&mut self) -> bool {
        if !self.sync_pending.is_empty()
            && self
                .sync_started_at
                .is_some_and(|started| started.elapsed() >= SYNC_OUTPUT_TIMEOUT)
        {
            let pending = std::mem::take(&mut self.sync_pending);
            self.sync_started_at = None;
            self.inline.process(&mut self.parser, &pending);
            return true;
        }
        false
    }

    pub fn write_focus(&mut self, focused: bool) -> Result<()> {
        if !self.inline.focus_events() {
            return Ok(());
        }
        let seq: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
        self.write(seq)
    }

    pub fn alternate_scroll_mode(&self) -> bool {
        self.inline.alternate_scroll()
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    pub(crate) fn inline(&self) -> &InlineScrollback {
        &self.inline
    }

    /// What the session is doing, as its terminal reads it: the title it
    /// writes, how often it paints, whether it has hidden the cursor.
    pub fn activity(&self) -> Activity {
        self.activity.report(now_ms())
    }

    /// A session with no process behind it whose output is whatever a test
    /// sends down the returned channel.
    #[cfg(test)]
    fn queued(width: u16, height: u16) -> (Self, mpsc::Sender<TerminalEvent>) {
        let (sender, events) = mpsc::channel();
        let mut session = Self::detached(width, height);
        session.events = Some(events);
        (session, sender)
    }

    #[cfg(test)]
    pub(crate) fn queued_for_app_test(width: u16, height: u16) -> (Self, TestTerminalSender) {
        let (session, sender) = Self::queued(width, height);
        (session, TestTerminalSender(sender))
    }

    /// A session with no process behind it, for tests that only exercise the
    /// emulator side.
    #[cfg(test)]
    pub(crate) fn detached(width: u16, height: u16) -> Self {
        Self {
            parser: vt100::Parser::new(height, width, SCROLLBACK_LINES),
            inline: InlineScrollback::default(),
            activity: ActivityTracker::default(),
            sync_pending: Vec::new(),
            sync_tail: Vec::new(),
            sync_started_at: None,
            initial_seed_pending: false,
            master: None,
            writer: None,
            child: None,
            events: None,
            daemon: None,
            closed: false,
            width,
            height,
            resize_seq: Arc::new(AtomicU64::new(0)),
        }
    }

    /// A session with no process behind it that keeps every byte written to
    /// it, for tests of what reaches the program.
    #[cfg(test)]
    pub(crate) fn recording(width: u16, height: u16) -> (Self, RecordedInput) {
        let input = RecordedInput::default();
        let mut session = Self::detached(width, height);
        session.writer = Some(Box::new(input.clone()));
        (session, input)
    }

    #[cfg(test)]
    pub(crate) fn process_output_for_test(&mut self, bytes: &[u8]) {
        self.inline.process(&mut self.parser, bytes);
    }

    /// The text on the live screen, whatever the view is scrolled to. Reading
    /// [`Self::screen`] instead answers with the rows the user is looking at,
    /// which is the past — and past a screenful of scrollback, vt100 0.15 reads
    /// them through a subtraction that underflows and returns more rows than
    /// the screen has.
    pub fn live_contents(&mut self) -> String {
        let offset = self.parser.screen().scrollback();
        if offset == 0 {
            return self.parser.screen().contents();
        }
        self.parser.set_scrollback(0);
        let contents = self.parser.screen().contents();
        self.parser.set_scrollback(offset);
        contents
    }

    /// Move the visible window `rows` lines up into rendered scrollback (0 is the
    /// live bottom). vt100 clamps to what the buffer actually holds; read the
    /// applied position back with [`Self::scrollback`].
    pub fn set_scrollback(&mut self, rows: usize) {
        self.parser.set_scrollback(rows);
    }

    /// The current scrollback offset in rows from the live bottom.
    pub fn scrollback(&self) -> usize {
        self.parser.screen().scrollback()
    }

    /// The deepest scrollback offset the emulator currently retains. It is 0
    /// when the screen has no buffered history — an agent painting a
    /// self-contained view on the alternate screen, say — rather than flowing
    /// finished lines off the top. The live view is restored before returning,
    /// so this reads as a side-effect-free query.
    pub fn max_scrollback(&mut self) -> usize {
        let current = self.parser.screen().scrollback();
        self.parser.set_scrollback(usize::MAX);
        let max = self.parser.screen().scrollback();
        self.parser.set_scrollback(current);
        max
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn is_daemon(&self) -> bool {
        self.daemon.is_some()
    }

    pub fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        let width = width.max(20);
        let height = height.max(5);
        if self.width == width && self.height == height {
            return Ok(());
        }
        self.resize_seq.fetch_add(1, Ordering::Relaxed);
        if let Some(daemon) = &self.daemon {
            // Fire and forget: the controller resizes from the render loop, so
            // waiting for the daemon's acknowledgement would stall every pane
            // for a full round trip whenever the layout changes.
            daemon.bridges.resize_detached(
                &daemon.target,
                daemon.session_id.clone(),
                width,
                height,
            )?;
        } else if let Some(master) = &self.master {
            master
                .resize(PtySize {
                    rows: height,
                    cols: width,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .context("failed to resize embedded PTY")?;
        }
        debug::log("pty", format!("resized to {width}x{height}"));
        self.activity.note_redraw(now_ms());
        self.width = width;
        self.height = height;
        // When attached to a daemon that announces PTY geometry in-band via
        // `OSC 1337;MuxloomSize=WxH`, keep `self.parser` synced to the daemon's
        // true PTY dimensions until the in-band marker arrives. This prevents
        // line-wrap corruption on both in-flight pre-resize bytes and
        // multi-viewer sessions where another active viewer owns the PTY size.
        if self.daemon.is_some() && self.inline.daemon_tracks_pty_size() {
            return Ok(());
        }
        if !self.sync_tail.is_empty() {
            let tail = std::mem::take(&mut self.sync_tail);
            self.inline.process(&mut self.parser, &tail);
        }
        if !self.sync_pending.is_empty() {
            let pending = std::mem::take(&mut self.sync_pending);
            self.sync_started_at = None;
            self.inline.process(&mut self.parser, &pending);
        }
        let scrolled = resize_parser(&mut self.parser, height, width);
        self.inline.on_resize(
            self.parser.screen().alternate_screen(),
            height,
            width,
            scrolled,
        );
        self.inline.reset();
        Ok(())
    }

    /// Re-assert the current `width × height` on the daemon PTY without
    /// altering the local parser. When another viewer (e.g. a phone terminal)
    /// resized the same daemon session in the meantime, this snaps the child
    /// back to this viewer's dimensions on focus or re-activation.
    pub fn sync_daemon_size(&mut self) -> Result<()> {
        let Some(daemon) = &self.daemon else {
            return Ok(());
        };
        daemon.bridges.resize_detached(
            &daemon.target,
            daemon.session_id.clone(),
            self.width,
            self.height,
        )
    }

    /// Ask the attached runtime to repaint at the current size. Reattaching an
    /// agent can restore a snapshot captured between two frames of a
    /// differential TUI; nudging the PTY size down by 1 column (never wider
    /// than our local parser, so a transient frame cannot wrap past the right
    /// edge) and restoring after a brief pause ensures Node/Ink/Rust TUIs such
    /// as `agy`, Claude Code, and Codex do not coalesce the two SIGWINCHes and
    /// always finish painted at the exact true `width × height`.
    pub fn refresh(&mut self) -> Result<()> {
        let width = self.width;
        let height = self.height;
        let nudge = if width > 20 {
            width - 1
        } else {
            width.saturating_add(1)
        };
        let seq = self.resize_seq.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(daemon) = &self.daemon {
            daemon.bridges.resize_detached(
                &daemon.target,
                daemon.session_id.clone(),
                nudge,
                height,
            )?;
            let bridges = daemon.bridges.clone();
            let target = daemon.target.clone();
            let session_id = daemon.session_id.clone();
            let guard = Arc::clone(&self.resize_seq);
            let _ = thread::Builder::new()
                .name("muxloom-refresh".into())
                .spawn(move || {
                    thread::sleep(Duration::from_millis(30));
                    if guard.load(Ordering::Relaxed) == seq {
                        let _ = bridges.resize_detached(&target, session_id, width, height);
                    }
                });
        } else if let Some(master) = &self.master {
            master
                .resize(PtySize {
                    rows: height,
                    cols: nudge,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .context("failed to refresh embedded PTY")?;
            master
                .resize(PtySize {
                    rows: height,
                    cols: width,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .context("failed to restore embedded PTY size")?;
        }
        debug::log(
            "pty",
            format!("refreshed at {width}x{height} (nudge={nudge})"),
        );
        self.activity.note_redraw(now_ms());
        Ok(())
    }

    pub fn write_key(&mut self, key: KeyEvent) -> Result<()> {
        if let Some(bytes) = encode_key(key, self.parser.screen().application_cursor()) {
            self.write(&bytes)?;
        }
        Ok(())
    }

    pub fn write_paste(&mut self, text: &str) -> Result<()> {
        let bracketed = self.parser.screen().bracketed_paste();
        let mut bytes = Vec::with_capacity(text.len() + usize::from(bracketed) * 12);
        if bracketed {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(text.as_bytes());
        if bracketed {
            bytes.extend_from_slice(b"\x1b[201~");
        }
        self.write(&bytes)
    }

    pub fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.write(bytes)
    }

    pub fn write_mouse(&mut self, event: MouseEvent, column: u16, row: u16) -> Result<bool> {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let clamped_col = if cols > 0 {
            column.min(cols - 1)
        } else {
            column
        };
        let clamped_row = if rows > 0 { row.min(rows - 1) } else { row };
        let Some(bytes) = mouse_report(
            screen.mouse_protocol_mode(),
            screen.mouse_protocol_encoding(),
            event,
            clamped_col,
            clamped_row,
        ) else {
            return Ok(false);
        };
        self.write(&bytes)?;
        Ok(true)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.activity.note_input(now_ms());
        if let Some(daemon) = &self.daemon {
            daemon.stream.write(bytes)
        } else {
            let writer = self
                .writer
                .as_mut()
                .context("embedded terminal has no writer")?;
            writer
                .write_all(bytes)
                .context("failed to write to embedded terminal")?;
            writer.flush().context("failed to flush embedded terminal")
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

/// Length of the longest strict prefix of `needle` that appears at the very
/// end of `haystack` (so a marker split across two PTY reads is reassembled).
fn trailing_prefix_len(haystack: &[u8], needle: &[u8]) -> usize {
    let max_len = haystack.len().min(needle.len().saturating_sub(1));
    for len in (1..=max_len).rev() {
        if haystack[haystack.len() - len..] == needle[..len] {
            return len;
        }
    }
    0
}

const MAX_CSI_PARAMS: usize = 256;
const MAX_REP_COUNT: u16 = 4096;

/// Extra per-cell SGR attribute bitflags that `vt100 0.15` does not expose on
/// [`vt100::Cell`].
pub(crate) const EXTRA_DIM: u8 = 0b0000_0001;
pub(crate) const EXTRA_STRIKE: u8 = 0b0000_0010;

/// Sparse extra attributes (`DIM` / `STRIKETHROUGH`) and multi-codepoint
/// grapheme overrides (ZWJ / skin-tone emoji clusters) for a single row.
#[derive(Debug, Default, Clone)]
struct ExtraRow {
    flags: Vec<u8>,
    graphemes: Vec<(u16, String)>,
}

impl ExtraRow {
    fn is_empty(&self) -> bool {
        self.flags.is_empty() && self.graphemes.is_empty()
    }

    fn flag_at(&self, col: u16) -> u8 {
        self.flags.get(usize::from(col)).copied().unwrap_or(0)
    }

    fn grapheme_at(&self, col: u16) -> Option<&str> {
        self.graphemes
            .iter()
            .find(|(c, _)| *c == col)
            .map(|(_, s)| s.as_str())
    }

    fn set_flag(&mut self, col: u16, flag: u8) {
        let idx = usize::from(col);
        if flag == 0 {
            if let Some(slot) = self.flags.get_mut(idx) {
                *slot = 0;
            }
            while self.flags.last() == Some(&0) {
                self.flags.pop();
            }
            return;
        }
        if self.flags.len() <= idx {
            self.flags.resize(idx + 1, 0);
        }
        self.flags[idx] = flag;
    }

    fn set_grapheme(&mut self, col: u16, grapheme: String) {
        if let Some((_, existing)) = self.graphemes.iter_mut().find(|(c, _)| *c == col) {
            *existing = grapheme;
        } else {
            self.graphemes.push((col, grapheme));
        }
    }

    fn clear_grapheme(&mut self, col: u16) {
        if let Some(pos) = self.graphemes.iter().position(|(c, _)| *c == col) {
            self.graphemes.swap_remove(pos);
        }
    }

    fn clear_range(&mut self, start: u16, end: u16) {
        let s = usize::from(start);
        let e = usize::from(end).min(self.flags.len());
        if s < e {
            self.flags[s..e].fill(0);
            while self.flags.last() == Some(&0) {
                self.flags.pop();
            }
        }
        self.graphemes.retain(|(c, _)| *c < start || *c >= end);
    }

    fn insert_cells(&mut self, col: u16, count: u16, cols: u16) {
        if count == 0 || col >= cols {
            return;
        }
        let idx = usize::from(col);
        let cnt = usize::from(count);
        let max_cols = usize::from(cols);
        if !self.flags.is_empty() && idx < self.flags.len() {
            let insert_len = cnt.min(max_cols.saturating_sub(idx));
            self.flags
                .splice(idx..idx, std::iter::repeat_n(0u8, insert_len));
            self.flags.truncate(max_cols);
            while self.flags.last() == Some(&0) {
                self.flags.pop();
            }
        }
        self.graphemes.retain_mut(|(c, _)| {
            if *c >= col {
                let next = c.saturating_add(count);
                if next >= cols {
                    return false;
                }
                *c = next;
            }
            true
        });
    }

    fn delete_cells(&mut self, col: u16, count: u16, cols: u16) {
        if count == 0 || col >= cols {
            return;
        }
        let idx = usize::from(col);
        let cnt = usize::from(count);
        if idx < self.flags.len() {
            let end = (idx + cnt).min(self.flags.len());
            self.flags.drain(idx..end);
            while self.flags.last() == Some(&0) {
                self.flags.pop();
            }
        }
        let end_col = col.saturating_add(count);
        self.graphemes.retain_mut(|(c, _)| {
            if *c >= col && *c < end_col {
                return false;
            }
            if *c >= end_col {
                *c -= count;
            }
            true
        });
    }

    fn truncate(&mut self, cols: u16) {
        let max_cols = usize::from(cols);
        if self.flags.len() > max_cols {
            self.flags.truncate(max_cols);
            while self.flags.last() == Some(&0) {
                self.flags.pop();
            }
        }
        self.graphemes.retain(|(c, _)| *c < cols);
    }
}

/// Lazily-allocated overlay mirroring `vt100`'s primary/alt grids and primary
/// scrollback for `EXTRA_DIM`, `EXTRA_STRIKE`, and ZWJ/skin-tone graphemes.
#[derive(Debug, Default)]
struct ExtraGrid {
    ever_used: bool,
    primary: Vec<Option<Box<ExtraRow>>>,
    alt: Vec<Option<Box<ExtraRow>>>,
    primary_scrollback: VecDeque<Option<Box<ExtraRow>>>,
}

impl ExtraGrid {
    fn rows_mut(&mut self, in_alt: bool, height: u16) -> &mut Vec<Option<Box<ExtraRow>>> {
        let rows = if in_alt {
            &mut self.alt
        } else {
            &mut self.primary
        };
        let target = usize::from(height);
        if rows.len() < target {
            rows.resize_with(target, || None);
        }
        rows
    }

    fn row_for_view(&self, in_alt: bool, scrollback: usize, row: u16) -> Option<&ExtraRow> {
        if !self.ever_used {
            return None;
        }
        let r = usize::from(row);
        if in_alt || scrollback == 0 {
            let rows = if in_alt { &self.alt } else { &self.primary };
            return rows.get(r).and_then(|entry| entry.as_deref());
        }
        if r < scrollback {
            let sb_idx = self.primary_scrollback.len().checked_sub(scrollback - r)?;
            self.primary_scrollback
                .get(sb_idx)
                .and_then(|entry| entry.as_deref())
        } else {
            self.primary
                .get(r - scrollback)
                .and_then(|entry| entry.as_deref())
        }
    }

    fn flags(&self, in_alt: bool, scrollback: usize, row: u16, col: u16) -> u8 {
        self.row_for_view(in_alt, scrollback, row)
            .map_or(0, |r| r.flag_at(col))
    }

    fn grapheme(&self, in_alt: bool, scrollback: usize, row: u16, col: u16) -> Option<&str> {
        self.row_for_view(in_alt, scrollback, row)
            .and_then(|r| r.grapheme_at(col))
    }

    fn set_flag(&mut self, in_alt: bool, height: u16, row: u16, col: u16, flag: u8) {
        if flag == 0 && !self.ever_used {
            return;
        }
        if flag != 0 {
            self.ever_used = true;
        }
        let rows = self.rows_mut(in_alt, height);
        let idx = usize::from(row);
        if idx >= rows.len() {
            return;
        }
        if flag == 0 {
            if let Some(entry) = rows[idx].as_mut() {
                entry.set_flag(col, 0);
                entry.clear_grapheme(col);
                if entry.is_empty() {
                    rows[idx] = None;
                }
            }
            return;
        }
        let entry = rows[idx].get_or_insert_with(|| Box::new(ExtraRow::default()));
        entry.set_flag(col, flag);
        entry.clear_grapheme(col);
    }

    fn set_grapheme(&mut self, in_alt: bool, height: u16, row: u16, col: u16, grapheme: String) {
        self.ever_used = true;
        let rows = self.rows_mut(in_alt, height);
        let idx = usize::from(row);
        if idx >= rows.len() {
            return;
        }
        let entry = rows[idx].get_or_insert_with(|| Box::new(ExtraRow::default()));
        entry.set_grapheme(col, grapheme);
    }

    fn erase_all(&mut self, in_alt: bool, mode: u16, height: u16, cur_row: u16, cur_col: u16) {
        if !self.ever_used {
            return;
        }
        let rows = self.rows_mut(in_alt, height);
        let r = usize::from(cur_row);
        match mode {
            0 => {
                if let Some(Some(entry)) = rows.get_mut(r) {
                    entry.clear_range(cur_col, u16::MAX);
                    if entry.is_empty() {
                        rows[r] = None;
                    }
                }
                for slot in rows.iter_mut().skip(r + 1) {
                    *slot = None;
                }
            }
            1 => {
                for slot in rows.iter_mut().take(r) {
                    *slot = None;
                }
                if let Some(Some(entry)) = rows.get_mut(r) {
                    entry.clear_range(0, cur_col.saturating_add(1));
                    if entry.is_empty() {
                        rows[r] = None;
                    }
                }
            }
            2 => {
                for slot in rows.iter_mut() {
                    *slot = None;
                }
            }
            _ => {}
        }
    }

    fn erase_row(&mut self, in_alt: bool, mode: u16, row: u16, cur_col: u16) {
        if !self.ever_used {
            return;
        }
        let rows = if in_alt {
            &mut self.alt
        } else {
            &mut self.primary
        };
        let r = usize::from(row);
        let Some(Some(entry)) = rows.get_mut(r) else {
            return;
        };
        match mode {
            0 => entry.clear_range(cur_col, u16::MAX),
            1 => entry.clear_range(0, cur_col.saturating_add(1)),
            2 => {
                rows[r] = None;
                return;
            }
            _ => return,
        }
        if entry.is_empty() {
            rows[r] = None;
        }
    }

    fn erase_cells(&mut self, in_alt: bool, row: u16, cur_col: u16, count: u16) {
        if !self.ever_used {
            return;
        }
        let rows = if in_alt {
            &mut self.alt
        } else {
            &mut self.primary
        };
        let r = usize::from(row);
        let Some(Some(entry)) = rows.get_mut(r) else {
            return;
        };
        entry.clear_range(cur_col, cur_col.saturating_add(count));
        if entry.is_empty() {
            rows[r] = None;
        }
    }

    fn insert_cells(&mut self, in_alt: bool, row: u16, cur_col: u16, count: u16, cols: u16) {
        if !self.ever_used {
            return;
        }
        let rows = if in_alt {
            &mut self.alt
        } else {
            &mut self.primary
        };
        if let Some(Some(entry)) = rows.get_mut(usize::from(row)) {
            entry.insert_cells(cur_col, count, cols);
        }
    }

    fn delete_cells(&mut self, in_alt: bool, row: u16, cur_col: u16, count: u16, cols: u16) {
        if !self.ever_used {
            return;
        }
        let rows = if in_alt {
            &mut self.alt
        } else {
            &mut self.primary
        };
        let r = usize::from(row);
        if let Some(Some(entry)) = rows.get_mut(r) {
            entry.delete_cells(cur_col, count, cols);
            if entry.is_empty() {
                rows[r] = None;
            }
        }
    }

    fn insert_lines(&mut self, in_alt: bool, height: u16, bottom: u16, cur_row: u16, count: u16) {
        if !self.ever_used || height == 0 || cur_row > bottom {
            return;
        }
        let rows = self.rows_mut(in_alt, height);
        let b = usize::from(bottom).min(rows.len().saturating_sub(1));
        let r = usize::from(cur_row).min(b);
        let steps = usize::from(count).min(b - r + 1);
        for _ in 0..steps {
            rows.remove(b);
            rows.insert(r, None);
        }
    }

    fn delete_lines(&mut self, in_alt: bool, height: u16, bottom: u16, cur_row: u16, count: u16) {
        if !self.ever_used || height == 0 || cur_row > bottom {
            return;
        }
        let rows = self.rows_mut(in_alt, height);
        let b = usize::from(bottom).min(rows.len().saturating_sub(1));
        let r = usize::from(cur_row).min(b);
        let steps = usize::from(count).min(b - r + 1);
        for _ in 0..steps {
            rows.remove(r);
            rows.insert(b, None);
        }
    }

    fn scroll_up(
        &mut self,
        in_alt: bool,
        height: u16,
        top: u16,
        bottom: u16,
        count: u16,
        scrollback_cap: usize,
    ) {
        if !self.ever_used || height == 0 || top > bottom {
            return;
        }
        let full_screen = !in_alt && top == 0 && bottom + 1 >= height;
        let rows = self.rows_mut(in_alt, height);
        let b = usize::from(bottom).min(rows.len().saturating_sub(1));
        let t = usize::from(top).min(b);
        let steps = usize::from(count).min(b - t + 1);
        let mut pushed = Vec::new();
        for _ in 0..steps {
            let removed = rows.remove(t);
            rows.insert(b, None);
            if full_screen && scrollback_cap > 0 {
                pushed.push(removed);
            }
        }
        for row in pushed {
            self.primary_scrollback.push_back(row);
            while self.primary_scrollback.len() > scrollback_cap {
                self.primary_scrollback.pop_front();
            }
        }
    }

    fn scroll_down(&mut self, in_alt: bool, height: u16, top: u16, bottom: u16, count: u16) {
        if !self.ever_used || height == 0 || top > bottom {
            return;
        }
        let rows = self.rows_mut(in_alt, height);
        let b = usize::from(bottom).min(rows.len().saturating_sub(1));
        let t = usize::from(top).min(b);
        let steps = usize::from(count).min(b - t + 1);
        for _ in 0..steps {
            rows.remove(b);
            rows.insert(t, None);
        }
    }

    fn clear_alt(&mut self) {
        self.alt.clear();
    }

    fn reset_all(&mut self) {
        self.ever_used = false;
        self.primary.clear();
        self.alt.clear();
        self.primary_scrollback.clear();
    }

    fn on_resize(
        &mut self,
        in_alt: bool,
        new_height: u16,
        new_width: u16,
        scrolled_primary: u16,
        scrollback_cap: usize,
    ) {
        if !self.ever_used {
            return;
        }
        if scrolled_primary > 0 && !in_alt {
            let old_h = self.primary.len().min(usize::from(u16::MAX)) as u16;
            if old_h > 0 {
                self.scroll_up(false, old_h, 0, old_h - 1, scrolled_primary, scrollback_cap);
            }
        }
        let target = usize::from(new_height);
        for grid in [&mut self.primary, &mut self.alt] {
            grid.resize_with(target, || None);
            for slot in grid.iter_mut() {
                if let Some(entry) = slot.as_mut() {
                    entry.truncate(new_width);
                    if entry.is_empty() {
                        *slot = None;
                    }
                }
            }
        }
    }
}

/// Keeps the scrollback of agents that pin a footer with a scroll region, and
/// bridges modern alt-screen / VT sequences that `vt100 0.15` omits (`?1047`,
/// `?1048`, `?7` DECAWM, `CSI s/u`, `CBT`/`CHT`/`REP`/`HPB`/`VPB`,
/// `CNL`/`CPL`/`HVP`/`HPA`/`HPR`/`VPR`, `ESC D/E`, `ESC ( 0` line drawing,
/// `CSI ! p` DECSTR, `?1004`, `?1007`, `DECOM`, colon & underline-color SGR,
/// `SGR 2`/`9` dim & strikethrough, `DECSTBM` origin homing, scroll-region
/// guards on `IL`/`DL`/`RI`, and `unicode-width 0.2` emoji/VS16/ZWJ/skin-tone
/// width sync).
///
/// Primary and alternate screen scroll regions are tracked independently so a
/// region installed on one buffer never leaks onto the other across an
/// alt-screen transition.
#[derive(Debug)]
pub(crate) struct InlineScrollback {
    scan: Scan,
    pending: Vec<u8>,
    params: Vec<u8>,
    primary_footer_top: Option<u16>,
    primary_region: Option<(u16, u16)>,
    alt_region: Option<(u16, u16)>,
    in_alt: bool,
    origin_mode: bool,
    auto_wrap: bool,
    saved_auto_wrap: bool,
    focus_events: bool,
    alternate_scroll: Option<bool>,
    question_private: bool,
    other_private: bool,
    str_is_osc: bool,
    g0_line_drawing: bool,
    charset_target: u8,
    cur_extra: u8,
    saved_extra: u8,
    extras: ExtraGrid,
    scrollback_cap: usize,
    utf8_buf: [u8; 4],
    utf8_len: usize,
    utf8_expected: usize,
    last_graphic: Option<char>,
    last_cell_pos: Option<(u16, u16)>,
    pending_zwj: bool,
    #[cfg_attr(not(unix), allow(dead_code))]
    capture_primary_snapshot: bool,
    #[cfg_attr(not(unix), allow(dead_code))]
    primary_snapshot: Option<Vec<u8>>,
    osc_buf: Vec<u8>,
    daemon_tracks_pty_size: bool,
}

/// In-band OSC marker emitted by `muxloomd` at the start of every PTY snapshot
/// and immediately before every PTY resize so all attached viewers synchronize
/// their local `vt100::Parser` dimensions to the child's actual `TIOCGWINSZ`.
#[cfg(any(unix, test))]
pub(crate) fn muxloom_size_osc(columns: u16, rows: u16) -> Vec<u8> {
    format!("\x1b]1337;MuxloomSize={columns}x{rows}\x07").into_bytes()
}

impl Default for InlineScrollback {
    fn default() -> Self {
        Self {
            scan: Scan::Ground,
            pending: Vec::new(),
            params: Vec::new(),
            primary_footer_top: None,
            primary_region: None,
            alt_region: None,
            in_alt: false,
            origin_mode: false,
            auto_wrap: true,
            saved_auto_wrap: true,
            focus_events: false,
            alternate_scroll: None,
            question_private: false,
            other_private: false,
            str_is_osc: false,
            g0_line_drawing: false,
            charset_target: 0,
            cur_extra: 0,
            saved_extra: 0,
            extras: ExtraGrid::default(),
            scrollback_cap: SCROLLBACK_LINES,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            last_graphic: None,
            last_cell_pos: None,
            pending_zwj: false,
            capture_primary_snapshot: false,
            primary_snapshot: None,
            osc_buf: Vec::new(),
            daemon_tracks_pty_size: false,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Scan {
    #[default]
    Ground,
    Escape,
    Charset,
    Csi,
    /// An OSC/DCS/APC/PM/SOS string, which runs until ST (or BEL for OSC) and
    /// may hold bytes that would otherwise read as newlines.
    Str,
    StrEscape,
}

impl InlineScrollback {
    /// Construct a tracker that also retains a non-empty primary screen
    /// snapshot when the session enters the alternate screen.
    #[cfg(any(unix, test))]
    pub(crate) fn with_primary_snapshot() -> Self {
        Self {
            capture_primary_snapshot: true,
            scrollback_cap: 0,
            ..Self::default()
        }
    }

    /// Forget tracked scroll regions after a resize while preserving buffer
    /// identity, wrap/focus/alternate-scroll modes, and any saved primary
    /// snapshot.
    pub(crate) fn reset(&mut self) {
        self.scan = Scan::Ground;
        self.pending.clear();
        self.params.clear();
        self.question_private = false;
        self.other_private = false;
        self.str_is_osc = false;
        self.osc_buf.clear();
        self.primary_footer_top = None;
        self.primary_region = None;
        self.alt_region = None;
        self.utf8_len = 0;
        self.utf8_expected = 0;
        self.last_graphic = None;
        self.last_cell_pos = None;
        self.pending_zwj = false;
    }

    pub(crate) fn on_resize(
        &mut self,
        in_alt: bool,
        new_height: u16,
        new_width: u16,
        scrolled_primary: u16,
    ) {
        self.extras.on_resize(
            in_alt,
            new_height,
            new_width,
            scrolled_primary,
            self.scrollback_cap,
        );
    }

    pub(crate) fn extra_attrs(&self, scrollback: usize, row: u16, col: u16) -> u8 {
        self.extras.flags(self.in_alt, scrollback, row, col)
    }

    pub(crate) fn grapheme_override(&self, scrollback: usize, row: u16, col: u16) -> Option<&str> {
        self.extras.grapheme(self.in_alt, scrollback, row, col)
    }

    pub(crate) fn cur_extra(&self) -> u8 {
        self.cur_extra
    }

    pub(crate) fn focus_events(&self) -> bool {
        self.focus_events
    }

    pub(crate) fn alternate_scroll(&self) -> bool {
        // Match modern terminal emulators (xterm `alternateScroll`, Ghostty,
        // Kitty, WezTerm, iTerm2, Alacritty): wheel events on the alternate
        // screen translate to Up/Down cursor keys by default unless the
        // running program explicitly opted out via `CSI ? 1007 l` or claimed a
        // mouse-reporting protocol itself.
        self.alternate_scroll.unwrap_or(true)
    }

    #[cfg(any(unix, test))]
    pub(crate) fn alternate_scroll_setting(&self) -> Option<bool> {
        self.alternate_scroll
    }

    pub(crate) fn daemon_tracks_pty_size(&self) -> bool {
        self.daemon_tracks_pty_size
    }

    #[cfg(any(unix, test))]
    pub(crate) fn auto_wrap(&self) -> bool {
        self.auto_wrap
    }

    #[cfg(any(unix, test))]
    pub(crate) fn primary_snapshot(&self) -> Option<&[u8]> {
        self.in_alt
            .then_some(self.primary_snapshot.as_deref())
            .flatten()
    }

    fn active_region(&self) -> Option<(u16, u16)> {
        if self.in_alt {
            self.alt_region
        } else {
            self.primary_region
        }
    }

    fn flush_incomplete_utf8(&mut self, parser: &mut vt100::Parser) {
        if self.utf8_len > 0 {
            parser.process(&self.utf8_buf[..self.utf8_len]);
            self.utf8_len = 0;
            self.utf8_expected = 0;
        }
    }

    fn process_ground_byte(&mut self, parser: &mut vt100::Parser, byte: u8) {
        if self.utf8_len > 0 {
            if (byte & 0xc0) == 0x80 {
                self.utf8_buf[self.utf8_len] = byte;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_expected {
                    let len = self.utf8_len;
                    let buf = self.utf8_buf;
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    if let Ok(text) = std::str::from_utf8(&buf[..len])
                        && let Some(ch) = text.chars().next()
                    {
                        self.emit_graphic_char(parser, ch, &buf[..len]);
                    } else {
                        parser.process(&buf[..len]);
                    }
                }
                return;
            }
            self.flush_incomplete_utf8(parser);
        }

        if byte < 0x80 {
            if (0x20..=0x7e).contains(&byte) {
                self.emit_graphic_char(parser, byte as char, &[byte]);
            } else {
                parser.process(&[byte]);
            }
            return;
        }

        let expected = if (byte & 0xe0) == 0xc0 {
            2
        } else if (byte & 0xf0) == 0xe0 {
            3
        } else if (byte & 0xf8) == 0xf0 {
            4
        } else {
            parser.process(&[byte]);
            return;
        };
        self.utf8_buf[0] = byte;
        self.utf8_len = 1;
        self.utf8_expected = expected;
    }

    fn active_region_bounds(&self, rows: u16) -> (u16, u16) {
        self.active_region().unwrap_or((0, rows.saturating_sub(1)))
    }

    fn note_linefeed(&mut self, parser: &mut vt100::Parser) {
        let (rows, _) = parser.screen().size();
        if rows == 0 {
            return;
        }
        let (row, _) = parser.screen().cursor_position();
        let (top, bottom) = self.active_region_bounds(rows);
        if row == bottom && row >= top {
            self.extras
                .scroll_up(self.in_alt, rows, top, bottom, 1, self.scrollback_cap);
        }
    }

    fn emit_graphic_char(&mut self, parser: &mut vt100::Parser, ch: char, utf8: &[u8]) {
        let (rows, cols) = parser.screen().size();
        if cols == 0 || rows == 0 {
            parser.process(utf8);
            return;
        }

        // DEC Special Graphics (G0 line drawing): translate 0x60..=0x7e into
        // Unicode box-drawing glyphs before emitting.
        let mut mapped_buf = [0u8; 4];
        let (ch, utf8) = if self.g0_line_drawing
            && let Some(mapped) = dec_special_graphics(ch)
        {
            let encoded = mapped.encode_utf8(&mut mapped_buf).as_bytes();
            (mapped, encoded)
        } else {
            (ch, utf8)
        };

        // Join ZWJ sequences (e.g. 🧑‍💻, 👨‍👩‍👧‍👦, 🏳️‍🌈) and Fitzpatrick skin-tone
        // modifiers (e.g. 👍🏽) onto the active grapheme cell without advancing
        // vt100's cursor past the 2-column cluster boundary.
        if ch == '\u{200d}' {
            if let Some((r, c)) = self.last_cell_pos {
                let mut cluster = self
                    .extras
                    .grapheme(self.in_alt, 0, r, c)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        parser
                            .screen()
                            .cell(r, c)
                            .map(|cell| cell.contents())
                            .unwrap_or_default()
                    });
                if !cluster.is_empty() {
                    cluster.push('\u{200d}');
                    self.extras.set_grapheme(self.in_alt, rows, r, c, cluster);
                    self.pending_zwj = true;
                    return;
                }
            }
            parser.process(utf8);
            return;
        }
        if self.pending_zwj {
            self.pending_zwj = false;
            if !ch.is_ascii()
                && let Some((r, c)) = self.last_cell_pos
                && let Some(existing) = self.extras.grapheme(self.in_alt, 0, r, c)
            {
                let mut cluster = existing.to_string();
                cluster.push(ch);
                let now_wide = UnicodeWidthStr::width(cluster.as_str()) == 2;
                self.extras.set_grapheme(self.in_alt, rows, r, c, cluster);
                let (cur_row, cur_col) = parser.screen().cursor_position();
                if now_wide
                    && cur_row == r
                    && cur_col == c + 1
                    && cur_col < cols
                    && parser
                        .screen()
                        .cell(r, c)
                        .is_some_and(|cell| !cell.is_wide())
                {
                    parser.process(b" ");
                    self.extras
                        .set_flag(self.in_alt, rows, r, c + 1, self.cur_extra);
                }
                return;
            }
        }
        if ('\u{1f3fb}'..='\u{1f3ff}').contains(&ch)
            && let Some((r, c)) = self.last_cell_pos
        {
            let mut cluster = self
                .extras
                .grapheme(self.in_alt, 0, r, c)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    parser
                        .screen()
                        .cell(r, c)
                        .map(|cell| cell.contents())
                        .unwrap_or_default()
                });
            if !cluster.is_empty() {
                cluster.push(ch);
                self.extras.set_grapheme(self.in_alt, rows, r, c, cluster);
                return;
            }
        }
        if matches!(ch, '\u{fe0f}' | '\u{fe0e}' | '\u{20e3}')
            && let Some((r, c)) = self.last_cell_pos
            && let Some(existing) = self.extras.grapheme(self.in_alt, 0, r, c)
        {
            let mut cluster = existing.to_string();
            cluster.push(ch);
            let now_wide = UnicodeWidthStr::width(cluster.as_str()) == 2;
            self.extras.set_grapheme(self.in_alt, rows, r, c, cluster);
            let (cur_row, cur_col) = parser.screen().cursor_position();
            if now_wide
                && cur_row == r
                && cur_col == c + 1
                && cur_col < cols
                && parser
                    .screen()
                    .cell(r, c)
                    .is_some_and(|cell| !cell.is_wide())
            {
                parser.process(b" ");
                self.extras
                    .set_flag(self.in_alt, rows, r, c + 1, self.cur_extra);
            }
            return;
        }

        let v2_width = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        if v2_width > 0 {
            self.last_graphic = Some(ch);
        }

        if !self.auto_wrap {
            if v2_width > 0 {
                let (_, col) = parser.screen().cursor_position();
                if col.saturating_add(v2_width) > cols {
                    let target = cols.saturating_sub(v2_width).saturating_add(1);
                    parser.process(format!("\x1b[{target}G").as_bytes());
                }
                let (pre_row, pre_col) = parser.screen().cursor_position();
                parser.process(utf8);
                self.extras
                    .set_flag(self.in_alt, rows, pre_row, pre_col, self.cur_extra);
                self.last_cell_pos = Some((pre_row, pre_col));
                if v2_width == 2 {
                    let (post_row, post_col) = parser.screen().cursor_position();
                    let not_wide = parser
                        .screen()
                        .cell(pre_row, pre_col)
                        .is_some_and(|cell| !cell.is_wide());
                    if not_wide && post_row == pre_row && post_col == pre_col + 1 && post_col < cols
                    {
                        parser.process(b" ");
                    }
                    if pre_col + 1 < cols {
                        self.extras.set_flag(
                            self.in_alt,
                            rows,
                            pre_row,
                            pre_col + 1,
                            self.cur_extra,
                        );
                    }
                }
                if parser.screen().cursor_position().1 >= cols {
                    parser.process(format!("\x1b[{cols}G").as_bytes());
                }
            } else {
                let (pre_row, pre_col) = parser.screen().cursor_position();
                parser.process(utf8);
                if ch == '\u{fe0f}'
                    && pre_col > 0
                    && pre_col < cols
                    && parser.screen().cell(pre_row, pre_col - 1).is_some_and(|c| {
                        !c.is_wide() && UnicodeWidthStr::width(c.contents().as_str()) == 2
                    })
                {
                    parser.process(b" ");
                    self.extras
                        .set_flag(self.in_alt, rows, pre_row, pre_col, self.cur_extra);
                    if parser.screen().cursor_position().1 >= cols {
                        parser.process(format!("\x1b[{cols}G").as_bytes());
                    }
                }
            }
            return;
        }

        if ch == '\u{fe0f}' {
            let (pre_row, pre_col) = parser.screen().cursor_position();
            parser.process(utf8);
            if pre_col > 0
                && pre_col < cols
                && parser.screen().cell(pre_row, pre_col - 1).is_some_and(|c| {
                    !c.is_wide() && UnicodeWidthStr::width(c.contents().as_str()) == 2
                })
            {
                // Variation Selector 16 widened a width-1 symbol to 2 columns
                // (e.g. ⚠️, ⚙️, ✏️). vt100 0.15 only advanced 1 cell, so emit
                // the continuation blank to keep vt100's cursor synced with
                // modern terminals and TUIs like `agy`.
                parser.process(b" ");
                self.extras
                    .set_flag(self.in_alt, rows, pre_row, pre_col, self.cur_extra);
            }
            return;
        }

        if v2_width == 2 {
            let (pre_row, pre_col) = parser.screen().cursor_position();
            let (top, bottom) = self.active_region_bounds(rows);
            let in_region = pre_row >= top && pre_row <= bottom;
            if pre_col + 2 > cols && pre_col < cols {
                // Only 1 column remains on the line; if vt100 considers this
                // glyph width 1 it would not wrap before drawing. Wrap first so
                // wide glyphs never split across the right edge.
                if in_region && pre_row == bottom {
                    self.extras
                        .scroll_up(self.in_alt, rows, top, bottom, 1, self.scrollback_cap);
                }
                parser.process(b"\r\n");
            } else if pre_col >= cols && in_region && pre_row == bottom {
                self.extras
                    .scroll_up(self.in_alt, rows, top, bottom, 1, self.scrollback_cap);
            }
            let (after_row, after_col) = parser.screen().cursor_position();
            let draw_col = if after_col >= cols { 0 } else { after_col };
            let draw_row = if pre_col >= cols {
                if in_region {
                    if pre_row < bottom {
                        pre_row + 1
                    } else {
                        bottom
                    }
                } else {
                    (pre_row + 1).min(rows - 1)
                }
            } else {
                after_row
            };
            parser.process(utf8);
            self.extras
                .set_flag(self.in_alt, rows, draw_row, draw_col, self.cur_extra);
            self.last_cell_pos = Some((draw_row, draw_col));
            let (post_row, post_col) = parser.screen().cursor_position();
            let not_wide = parser
                .screen()
                .cell(draw_row, draw_col)
                .is_some_and(|cell| !cell.is_wide());
            if not_wide && post_row == draw_row && post_col == draw_col + 1 && post_col < cols {
                parser.process(b" ");
            }
            if draw_col + 1 < cols {
                self.extras
                    .set_flag(self.in_alt, rows, draw_row, draw_col + 1, self.cur_extra);
            }
            return;
        }

        if v2_width > 0 {
            let (pre_row, pre_col) = parser.screen().cursor_position();
            let (top, bottom) = self.active_region_bounds(rows);
            let in_region = pre_row >= top && pre_row <= bottom;
            let will_wrap = pre_col >= cols;
            if will_wrap && in_region && pre_row == bottom {
                self.extras
                    .scroll_up(self.in_alt, rows, top, bottom, 1, self.scrollback_cap);
            }
            let draw_row = if will_wrap {
                if in_region {
                    if pre_row < bottom {
                        pre_row + 1
                    } else {
                        bottom
                    }
                } else {
                    (pre_row + 1).min(rows - 1)
                }
            } else {
                pre_row
            };
            let draw_col = if will_wrap { 0 } else { pre_col };
            parser.process(utf8);
            self.extras
                .set_flag(self.in_alt, rows, draw_row, draw_col, self.cur_extra);
            self.last_cell_pos = Some((draw_row, draw_col));
            return;
        }

        parser.process(utf8);
    }

    pub(crate) fn process(&mut self, parser: &mut vt100::Parser, bytes: &[u8]) {
        self.in_alt = parser.screen().alternate_screen();
        let mut ground_start: Option<usize> = None;
        for (index, &byte) in bytes.iter().enumerate() {
            match self.scan {
                Scan::Ground => match byte {
                    0x1b => {
                        if let Some(start) = ground_start.take() {
                            parser.process(&bytes[start..index]);
                        }
                        self.flush_incomplete_utf8(parser);
                        self.pending_zwj = false;
                        self.pending.clear();
                        self.pending.push(0x1b);
                        self.scan = Scan::Escape;
                    }
                    b'\n' | 0x0b | 0x0c => {
                        if let Some(start) = ground_start.take() {
                            parser.process(&bytes[start..index]);
                        }
                        self.flush_incomplete_utf8(parser);
                        self.last_cell_pos = None;
                        self.pending_zwj = false;
                        if let Some(sequence) = self.scroll_rewrite(parser) {
                            let (rows, _) = parser.screen().size();
                            if let Some(bottom) = self.primary_footer_top {
                                self.extras.scroll_up(
                                    false,
                                    rows,
                                    0,
                                    rows.saturating_sub(1),
                                    1,
                                    self.scrollback_cap,
                                );
                                self.extras.insert_lines(
                                    false,
                                    rows,
                                    rows.saturating_sub(1),
                                    bottom,
                                    1,
                                );
                            }
                            parser.process(&sequence);
                        } else {
                            self.note_linefeed(parser);
                            parser.process(&bytes[index..=index]);
                        }
                    }
                    b'\r' | 0x08 | b'\t' => {
                        if let Some(start) = ground_start.take() {
                            parser.process(&bytes[start..index]);
                        }
                        self.flush_incomplete_utf8(parser);
                        self.last_cell_pos = None;
                        self.pending_zwj = false;
                        parser.process(&bytes[index..=index]);
                    }
                    _ if self.auto_wrap
                        && self.utf8_len == 0
                        && self.cur_extra == 0
                        && !self.g0_line_drawing
                        && !self.extras.ever_used
                        && !self.pending_zwj
                        && byte < 0x80 =>
                    {
                        if (0x20..=0x7e).contains(&byte) {
                            self.last_graphic = Some(byte as char);
                        }
                        if ground_start.is_none() {
                            ground_start = Some(index);
                        }
                    }
                    _ => {
                        if let Some(start) = ground_start.take() {
                            parser.process(&bytes[start..index]);
                        }
                        self.process_ground_byte(parser, byte);
                    }
                },
                Scan::Escape => {
                    self.pending.push(byte);
                    match byte {
                        b'[' => {
                            self.params.clear();
                            self.question_private = false;
                            self.other_private = false;
                            self.scan = Scan::Csi;
                        }
                        b'(' | b')' | b'*' | b'+' => {
                            self.charset_target = byte;
                            self.scan = Scan::Charset;
                        }
                        b']' | b'P' | b'X' | b'^' | b'_' => {
                            self.str_is_osc = byte == b']';
                            if self.str_is_osc {
                                self.osc_buf.clear();
                            }
                            let raw = std::mem::take(&mut self.pending);
                            parser.process(&raw);
                            self.scan = Scan::Str;
                        }
                        b'7' => {
                            self.saved_auto_wrap = self.auto_wrap;
                            self.saved_extra = self.cur_extra;
                            let raw = std::mem::take(&mut self.pending);
                            parser.process(&raw);
                            self.scan = Scan::Ground;
                        }
                        b'8' => {
                            self.auto_wrap = self.saved_auto_wrap;
                            self.cur_extra = self.saved_extra;
                            self.last_cell_pos = None;
                            let raw = std::mem::take(&mut self.pending);
                            parser.process(&raw);
                            self.scan = Scan::Ground;
                        }
                        b'c' => {
                            self.primary_footer_top = None;
                            self.primary_region = None;
                            self.alt_region = None;
                            self.in_alt = false;
                            self.origin_mode = false;
                            self.auto_wrap = true;
                            self.saved_auto_wrap = true;
                            self.focus_events = false;
                            self.alternate_scroll = None;
                            self.g0_line_drawing = false;
                            self.cur_extra = 0;
                            self.saved_extra = 0;
                            self.extras.reset_all();
                            self.primary_snapshot = None;
                            self.utf8_len = 0;
                            self.utf8_expected = 0;
                            self.last_graphic = None;
                            self.last_cell_pos = None;
                            self.pending_zwj = false;
                            let raw = std::mem::take(&mut self.pending);
                            parser.process(&raw);
                            self.scan = Scan::Ground;
                        }
                        b'D' => {
                            self.pending.clear();
                            self.scan = Scan::Ground;
                            self.last_cell_pos = None;
                            if let Some(sequence) = self.scroll_rewrite(parser) {
                                let (rows, _) = parser.screen().size();
                                if let Some(bottom) = self.primary_footer_top {
                                    self.extras.scroll_up(
                                        false,
                                        rows,
                                        0,
                                        rows.saturating_sub(1),
                                        1,
                                        self.scrollback_cap,
                                    );
                                    self.extras.insert_lines(
                                        false,
                                        rows,
                                        rows.saturating_sub(1),
                                        bottom,
                                        1,
                                    );
                                }
                                parser.process(&sequence);
                            } else {
                                self.note_linefeed(parser);
                                parser.process(b"\n");
                            }
                        }
                        b'E' => {
                            self.pending.clear();
                            self.scan = Scan::Ground;
                            self.last_cell_pos = None;
                            parser.process(b"\r");
                            if let Some(sequence) = self.scroll_rewrite(parser) {
                                let (rows, _) = parser.screen().size();
                                if let Some(bottom) = self.primary_footer_top {
                                    self.extras.scroll_up(
                                        false,
                                        rows,
                                        0,
                                        rows.saturating_sub(1),
                                        1,
                                        self.scrollback_cap,
                                    );
                                    self.extras.insert_lines(
                                        false,
                                        rows,
                                        rows.saturating_sub(1),
                                        bottom,
                                        1,
                                    );
                                }
                                parser.process(&sequence);
                            } else {
                                self.note_linefeed(parser);
                                parser.process(b"\n");
                            }
                        }
                        b'M' => {
                            let raw = std::mem::take(&mut self.pending);
                            self.scan = Scan::Ground;
                            self.last_cell_pos = None;
                            let (rows, _) = parser.screen().size();
                            let (row, _) = parser.screen().cursor_position();
                            if let Some((top, bottom)) = self.active_region()
                                && (row < top || row > bottom)
                            {
                                // RI outside the scroll region moves the cursor
                                // up without scrolling the region.
                                parser.process(b"\x1b[A");
                            } else {
                                let (top, bottom) = self.active_region_bounds(rows);
                                if row == top {
                                    self.extras.scroll_down(self.in_alt, rows, top, bottom, 1);
                                }
                                parser.process(&raw);
                            }
                        }
                        _ => {
                            let raw = std::mem::take(&mut self.pending);
                            parser.process(&raw);
                            self.scan = Scan::Ground;
                        }
                    }
                }
                Scan::Charset => {
                    self.pending.push(byte);
                    if self.charset_target == b'(' {
                        self.g0_line_drawing = byte == b'0';
                    }
                    let raw = std::mem::take(&mut self.pending);
                    parser.process(&raw);
                    self.scan = Scan::Ground;
                }
                Scan::Csi => {
                    if byte == 0x1b {
                        let raw = std::mem::take(&mut self.pending);
                        parser.process(&raw);
                        self.params.clear();
                        self.question_private = false;
                        self.other_private = false;
                        self.pending.push(0x1b);
                        self.scan = Scan::Escape;
                        continue;
                    }
                    self.pending.push(byte);
                    match byte {
                        b'?' if self.params.is_empty()
                            && !self.question_private
                            && !self.other_private =>
                        {
                            self.question_private = true;
                        }
                        0x3c..=0x3f | 0x20..=0x2f => {
                            self.other_private = true;
                        }
                        0x30..=0x3b => {
                            if self.params.len() < MAX_CSI_PARAMS {
                                self.params.push(byte);
                            } else {
                                let raw = std::mem::take(&mut self.pending);
                                parser.process(&raw);
                                self.params.clear();
                                self.scan = Scan::Ground;
                            }
                        }
                        0x40..=0x7e => {
                            self.scan = Scan::Ground;
                            self.finish_csi(parser, byte);
                        }
                        _ => {}
                    }
                }
                Scan::Str => {
                    if byte == 0x1b {
                        self.scan = Scan::StrEscape;
                        parser.process(&bytes[index..=index]);
                    } else if self.str_is_osc && byte == 0x07 {
                        self.scan = Scan::Ground;
                        parser.process(&bytes[index..=index]);
                        self.finish_osc(parser);
                    } else {
                        if self.str_is_osc && self.osc_buf.len() < 64 {
                            self.osc_buf.push(byte);
                        }
                        parser.process(&bytes[index..=index]);
                    }
                }
                Scan::StrEscape => {
                    let was_osc = self.str_is_osc && byte == b'\\';
                    self.scan = match byte {
                        b'\\' => Scan::Ground,
                        0x1b => Scan::StrEscape,
                        _ => Scan::Str,
                    };
                    parser.process(&bytes[index..=index]);
                    if was_osc {
                        self.finish_osc(parser);
                    }
                }
            }
        }
        if let Some(start) = ground_start {
            parser.process(&bytes[start..]);
        }
    }

    fn finish_osc(&mut self, parser: &mut vt100::Parser) {
        if self.capture_primary_snapshot {
            self.osc_buf.clear();
            return;
        }
        if let Some(rest) = self.osc_buf.strip_prefix(b"1337;MuxloomSize=")
            && let Ok(spec) = std::str::from_utf8(rest)
            && let Some((cols_str, rows_str)) = spec.split_once('x')
            && let (Ok(cols), Ok(rows)) = (cols_str.parse::<u16>(), rows_str.parse::<u16>())
        {
            let cols = cols.clamp(20, REPLAY_COLUMNS_LIMIT);
            let rows = rows.clamp(5, 500);
            self.daemon_tracks_pty_size = true;
            if parser.screen().size() != (rows, cols) {
                let scrolled = resize_parser(parser, rows, cols);
                let in_alt = parser.screen().alternate_screen();
                self.on_resize(in_alt, rows, cols, scrolled);
                self.primary_footer_top = None;
                self.primary_region = None;
                self.alt_region = None;
                self.last_cell_pos = None;
                self.pending_zwj = false;
            }
        }
        self.osc_buf.clear();
    }

    fn finish_csi(&mut self, parser: &mut vt100::Parser, final_byte: u8) {
        let raw = std::mem::take(&mut self.pending);
        if final_byte != b'm' {
            self.last_cell_pos = None;
            self.pending_zwj = false;
        }
        // DECSTR (`CSI ! p`): soft terminal reset.
        if self.other_private && !self.question_private && final_byte == b'p' && raw == b"\x1b[!p" {
            self.auto_wrap = true;
            self.origin_mode = false;
            self.g0_line_drawing = false;
            self.cur_extra = 0;
            self.primary_footer_top = None;
            if self.in_alt {
                self.alt_region = None;
            } else {
                self.primary_region = None;
            }
            parser.process(b"\x1b[r\x1b[m\x1b[?6l\x1b[?7h\x1b[?25h\x1b[?1l");
            return;
        }
        if self.question_private && !self.other_private && matches!(final_byte, b'h' | b'l') {
            self.handle_dec_private_mode(parser, final_byte == b'h', &raw);
            return;
        }
        if !self.question_private && !self.other_private {
            let (rows, cols) = parser.screen().size();
            let (cur_row, cur_col) = parser.screen().cursor_position();
            if final_byte == b'r' {
                parser.process(&raw);
                self.track_region(parser);
                // VT100/xterm: DECSTBM homes the cursor to (0, 0) when DECOM
                // is off, and to (scroll_top, 0) only when DECOM is on.
                // vt100 0.15 always moves to (scroll_top, 0), shifting
                // subsequent relative draws down by `top` rows.
                if !self.origin_mode && parser.screen().cursor_position() != (0, 0) {
                    parser.process(b"\x1b[1;1H");
                }
                return;
            }
            if matches!(final_byte, b'L' | b'M') {
                if let Some((top, bottom)) = self.active_region()
                    && (cur_row < top || cur_row > bottom)
                {
                    // VT100/xterm: IL and DL outside the scroll region are no-ops;
                    // vt100 0.15 would shift rows outside the region.
                    return;
                }
                let (_, bottom) = self.active_region_bounds(rows);
                let count = self.first_csi_param_or_one();
                if final_byte == b'L' {
                    self.extras
                        .insert_lines(self.in_alt, rows, bottom, cur_row, count);
                } else {
                    self.extras
                        .delete_lines(self.in_alt, rows, bottom, cur_row, count);
                }
                parser.process(&raw);
                return;
            }
            if matches!(final_byte, b'S' | b'T') {
                let (top, bottom) = self.active_region_bounds(rows);
                let count = self.first_csi_param_or_one();
                if final_byte == b'S' {
                    self.extras.scroll_up(
                        self.in_alt,
                        rows,
                        top,
                        bottom,
                        count,
                        self.scrollback_cap,
                    );
                } else {
                    self.extras
                        .scroll_down(self.in_alt, rows, top, bottom, count);
                }
                parser.process(&raw);
                return;
            }
            if matches!(final_byte, b'J' | b'K') {
                let mode = self.first_csi_param_or_zero();
                if final_byte == b'J' {
                    self.extras
                        .erase_all(self.in_alt, mode, rows, cur_row, cur_col);
                } else {
                    self.extras.erase_row(self.in_alt, mode, cur_row, cur_col);
                }
                parser.process(&raw);
                return;
            }
            if final_byte == b'X' {
                let count = self.first_csi_param_or_one();
                self.extras
                    .erase_cells(self.in_alt, cur_row, cur_col, count);
                parser.process(&raw);
                return;
            }
            if final_byte == b'@' {
                let count = self.first_csi_param_or_one();
                self.extras
                    .insert_cells(self.in_alt, cur_row, cur_col, count, cols);
                parser.process(&raw);
                return;
            }
            if final_byte == b'P' {
                let count = self.first_csi_param_or_one();
                self.extras
                    .delete_cells(self.in_alt, cur_row, cur_col, count, cols);
                parser.process(&raw);
                return;
            }
            if final_byte == b'b' {
                if let Some(ch) = self.last_graphic {
                    let count = self.first_csi_param_or_one().min(MAX_REP_COUNT);
                    let mut buf = [0u8; 4];
                    let encoded = ch.encode_utf8(&mut buf).as_bytes();
                    for _ in 0..count {
                        self.emit_graphic_char(parser, ch, encoded);
                    }
                }
                return;
            }
            if final_byte == b'm' {
                if let Some(normalized) = self.process_sgr(&self.params.clone()) {
                    parser.process(&normalized);
                } else {
                    parser.process(&raw);
                }
                return;
            }
            if final_byte == b's' && self.params.is_empty() {
                self.saved_auto_wrap = self.auto_wrap;
                self.saved_extra = self.cur_extra;
            } else if final_byte == b'u' && self.params.is_empty() {
                self.auto_wrap = self.saved_auto_wrap;
                self.cur_extra = self.saved_extra;
            }
            if let Some(translated) = self.translate_plain_csi(parser, final_byte) {
                parser.process(&translated);
                return;
            }
        }
        parser.process(&raw);
    }

    fn first_csi_param_or_zero(&self) -> u16 {
        std::str::from_utf8(&self.params)
            .ok()
            .and_then(|param_str| {
                param_str
                    .split(';')
                    .next()
                    .and_then(|part| part.parse::<u16>().ok())
            })
            .unwrap_or(0)
    }

    fn first_csi_param_or_one(&self) -> u16 {
        self.first_csi_param_or_zero().max(1)
    }

    /// Track `EXTRA_DIM` / `EXTRA_STRIKE` across all SGR sequences, normalize
    /// ITU T.416 colon subparameters (`38:2::r:g:b`, `4:3`, `58:...`), and
    /// strip semicolon underline colors (`58;5;n`, `58;2;r;g;b`, `59`) that
    /// `vt100 0.15` would otherwise misparse as standalone reset/inverse/color
    /// codes. Returns `Some(rewritten)` only when rewriting is needed.
    fn process_sgr(&mut self, params: &[u8]) -> Option<Vec<u8>> {
        if params.is_empty() {
            self.cur_extra = 0;
            return None;
        }
        let text = std::str::from_utf8(params).ok()?;
        let items: Vec<&str> = text.split(';').collect();
        let mut out: Vec<String> = Vec::with_capacity(items.len());
        let mut rewritten = false;
        let mut i = 0;
        while i < items.len() {
            let item = items[i];
            if item.contains(':') {
                rewritten = true;
                let parts: Vec<&str> = item.split(':').collect();
                match parts.as_slice() {
                    ["38" | "48", "2", _, r, g, b] | ["38" | "48", "2", r, g, b] => {
                        out.push(format!("{};2;{};{};{}", parts[0], r, g, b));
                    }
                    ["38" | "48", "5", idx] => {
                        out.push(format!("{};5;{}", parts[0], idx));
                    }
                    ["4", "0"] => out.push("24".into()),
                    ["4", "1" | "2" | "3" | "4" | "5"] => out.push("4".into()),
                    ["58", ..] => {}
                    _ => out.push(item.to_string()),
                }
                i += 1;
                continue;
            }
            let code = if item.is_empty() {
                0
            } else {
                item.parse::<u16>().unwrap_or(u16::MAX)
            };
            match code {
                0 => {
                    self.cur_extra = 0;
                    out.push(item.to_string());
                }
                2 => {
                    self.cur_extra |= EXTRA_DIM;
                    out.push(item.to_string());
                }
                9 => {
                    self.cur_extra |= EXTRA_STRIKE;
                    out.push(item.to_string());
                }
                22 => {
                    self.cur_extra &= !EXTRA_DIM;
                    out.push(item.to_string());
                }
                29 => {
                    self.cur_extra &= !EXTRA_STRIKE;
                    out.push(item.to_string());
                }
                38 | 48 => {
                    out.push(item.to_string());
                    if let Some(&mode) = items.get(i + 1) {
                        if mode == "5" && i + 2 < items.len() {
                            out.push(items[i + 1].to_string());
                            out.push(items[i + 2].to_string());
                            i += 3;
                            continue;
                        } else if mode == "2" && i + 4 < items.len() {
                            out.push(items[i + 1].to_string());
                            out.push(items[i + 2].to_string());
                            out.push(items[i + 3].to_string());
                            out.push(items[i + 4].to_string());
                            i += 5;
                            continue;
                        }
                    }
                }
                58 => {
                    // Strip semicolon underline-color payloads (`58;5;idx` or
                    // `58;2;r;g;b`) so vt100 never misreads `0`/`7`/`31` inside
                    // them as reset/inverse/foreground.
                    rewritten = true;
                    if let Some(&mode) = items.get(i + 1) {
                        if mode == "5" && i + 2 < items.len() {
                            i += 3;
                            continue;
                        } else if mode == "2" && i + 4 < items.len() {
                            i += 5;
                            continue;
                        }
                    }
                }
                59 => {
                    rewritten = true;
                }
                _ => out.push(item.to_string()),
            }
            i += 1;
        }
        if !rewritten {
            return None;
        }
        if out.is_empty() {
            return Some(Vec::new());
        }
        Some(format!("\x1b[{}m", out.join(";")).into_bytes())
    }

    fn handle_dec_private_mode(&mut self, parser: &mut vt100::Parser, set: bool, raw: &[u8]) {
        let modes: Vec<u16> = self
            .params
            .split(|byte| *byte == b';')
            .filter_map(|part| std::str::from_utf8(part).ok()?.parse::<u16>().ok())
            .collect();
        let needs_rewrite = modes.iter().any(|mode| matches!(mode, 1047 | 1048));
        let mut entering_alt = false;
        let mut leaving_alt = false;
        let mut clearing_alt = false;
        for &mode in &modes {
            match mode {
                47 | 1047 | 1049 => {
                    if set {
                        entering_alt = true;
                        if mode == 1049 {
                            self.saved_auto_wrap = self.auto_wrap;
                            self.saved_extra = self.cur_extra;
                            clearing_alt = true;
                        }
                    } else {
                        leaving_alt = true;
                        if mode == 1049 {
                            self.auto_wrap = self.saved_auto_wrap;
                            self.cur_extra = self.saved_extra;
                        } else if mode == 1047 {
                            clearing_alt = true;
                        }
                    }
                }
                6 => self.origin_mode = set,
                7 => self.auto_wrap = set,
                1004 => self.focus_events = set,
                1007 => self.alternate_scroll = Some(set),
                1048 => {
                    if set {
                        self.saved_auto_wrap = self.auto_wrap;
                        self.saved_extra = self.cur_extra;
                    } else {
                        self.auto_wrap = self.saved_auto_wrap;
                        self.cur_extra = self.saved_extra;
                    }
                }
                _ => {}
            }
        }
        if entering_alt && !self.in_alt {
            if self.capture_primary_snapshot && !parser.screen().contents().trim().is_empty() {
                self.primary_snapshot = Some(format_screen_state(parser.screen(), self));
            } else {
                self.primary_snapshot = None;
            }
            self.alt_region = None;
            self.origin_mode = false;
        }
        if clearing_alt {
            self.extras.clear_alt();
        }
        if !needs_rewrite {
            parser.process(raw);
        } else {
            let suffix = if set { 'h' } else { 'l' };
            let mut passthrough = Vec::new();
            let flush_passthrough = |parser: &mut vt100::Parser, items: &mut Vec<u16>| {
                if items.is_empty() {
                    return;
                }
                let joined = items
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(";");
                parser.process(format!("\x1b[?{joined}{suffix}").as_bytes());
                items.clear();
            };
            for &mode in &modes {
                match mode {
                    1047 => {
                        flush_passthrough(parser, &mut passthrough);
                        if set {
                            parser.process(b"\x1b[?47h");
                        } else {
                            parser.process(b"\x1b[2J\x1b[?47l");
                        }
                    }
                    1048 => {
                        flush_passthrough(parser, &mut passthrough);
                        parser.process(if set { b"\x1b7" } else { b"\x1b8" });
                    }
                    other => passthrough.push(other),
                }
            }
            flush_passthrough(parser, &mut passthrough);
        }
        self.in_alt = parser.screen().alternate_screen();
        if leaving_alt && !self.in_alt {
            self.primary_snapshot = None;
            self.origin_mode = false;
        }
    }

    fn translate_plain_csi(&self, parser: &vt100::Parser, final_byte: u8) -> Option<Vec<u8>> {
        let param_str = std::str::from_utf8(&self.params).ok()?;
        let first_or_one = || self.first_csi_param_or_one();
        match final_byte {
            b's' if param_str.is_empty() => Some(b"\x1b7".to_vec()),
            b'u' if param_str.is_empty() => Some(b"\x1b8".to_vec()),
            b'E' => Some(format!("\x1b[{}B\r", first_or_one()).into_bytes()),
            b'F' => Some(format!("\x1b[{}A\r", first_or_one()).into_bytes()),
            b'f' => Some(format!("\x1b[{param_str}H").into_bytes()),
            b'`' => Some(format!("\x1b[{}G", first_or_one()).into_bytes()),
            b'a' => Some(format!("\x1b[{}C", first_or_one()).into_bytes()),
            b'e' => Some(format!("\x1b[{}B", first_or_one()).into_bytes()),
            b'j' => Some(format!("\x1b[{}D", first_or_one()).into_bytes()),
            b'k' => Some(format!("\x1b[{}A", first_or_one()).into_bytes()),
            b'I' => {
                // CHT (Cursor Horizontal Tabulation): advance N 8-col tab stops.
                let n = first_or_one();
                let (_, cols) = parser.screen().size();
                let (_, col) = parser.screen().cursor_position();
                let clamped = col.min(cols.saturating_sub(1));
                let target = (clamped / 8)
                    .saturating_add(n)
                    .saturating_mul(8)
                    .min(cols.saturating_sub(1));
                Some(format!("\x1b[{}G", target.saturating_add(1)).into_bytes())
            }
            b'Z' => {
                // CBT (Cursor Backward Tabulation): retreat N 8-col tab stops.
                let n = first_or_one();
                let (_, cols) = parser.screen().size();
                let (_, col) = parser.screen().cursor_position();
                let clamped = col.min(cols.saturating_sub(1));
                let target = if clamped == 0 {
                    0
                } else {
                    ((clamped - 1) / 8).saturating_sub(n - 1).saturating_mul(8)
                };
                Some(format!("\x1b[{}G", target.saturating_add(1)).into_bytes())
            }
            _ => None,
        }
    }

    /// Record the region a `DECSTBM` just installed, canonicalised the way
    /// vt100 canonicalises it so the two never disagree about what is active.
    fn track_region(&mut self, parser: &vt100::Parser) {
        let (rows, _) = parser.screen().size();
        let mut params = self
            .params
            .split(|byte| *byte == b';')
            .map(|part| std::str::from_utf8(part).ok()?.parse::<u16>().ok());
        let top = params.next().flatten().unwrap_or(0).max(1);
        let bottom = match params.next().flatten().unwrap_or(0) {
            0 => rows,
            bottom => bottom,
        };
        let top = top - 1;
        let bottom = bottom.saturating_sub(1).min(rows.saturating_sub(1));
        let region = (top < bottom && !(top == 0 && bottom + 1 == rows)).then_some((top, bottom));
        if parser.screen().alternate_screen() {
            self.alt_region = region;
        } else {
            self.primary_region = region;
            self.primary_footer_top =
                (top == 0 && top < bottom && bottom + 1 < rows).then_some(bottom);
        }
    }

    /// The `DECSTBM` that reinstalls the active buffer's tracked region, for
    /// handing an emulator the region without replaying the stream that set it.
    #[cfg(any(unix, test))]
    pub(crate) fn region_sequence(&self) -> Option<String> {
        let (top, bottom) = if self.in_alt {
            self.alt_region?
        } else {
            self.primary_region?
        };
        Some(format!("\x1b[{};{}r", top + 1, bottom + 1))
    }

    /// The sequence that performs the pending scroll while keeping the line
    /// that leaves the top of the screen, or `None` when vt100 already keeps it.
    fn scroll_rewrite(&self, parser: &vt100::Parser) -> Option<Vec<u8>> {
        if self.origin_mode {
            return None;
        }
        let bottom = self.primary_footer_top?;
        let screen = parser.screen();
        if screen.alternate_screen() {
            // The alternate screen has no scrollback anywhere.
            return None;
        }
        let (rows, _) = screen.size();
        if bottom + 1 >= rows {
            return None;
        }
        let (row, column) = screen.cursor_position();
        if row != bottom {
            // Not at the region's last row, so this newline only moves the
            // cursor and no line leaves the screen.
            return None;
        }
        Some(
            format!(
                "\x1b[r\x1b[{rows};1H\n\
                 \x1b[{footer};{rows}r\x1b[{footer};1H\x1b[L\
                 \x1b[1;{footer}r\x1b[{};{}H",
                row + 1,
                column + 1,
                footer = bottom + 1,
            )
            .into_bytes(),
        )
    }
}

/// Standard VT100 DEC Special Graphics (`ESC ( 0`) character table.
fn dec_special_graphics(ch: char) -> Option<char> {
    Some(match ch {
        '`' => '◆',
        'a' => '▒',
        'f' => '°',
        'g' => '±',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SnapshotAttrs {
    fg: vt100::Color,
    bg: vt100::Color,
    bold: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
    extra: u8,
}

impl Default for SnapshotAttrs {
    fn default() -> Self {
        Self {
            fg: vt100::Color::Default,
            bg: vt100::Color::Default,
            bold: false,
            italic: false,
            underline: false,
            inverse: false,
            extra: 0,
        }
    }
}

impl SnapshotAttrs {
    fn from_cell(cell: &vt100::Cell, extra: u8) -> Self {
        Self {
            fg: cell.fgcolor(),
            bg: cell.bgcolor(),
            bold: cell.bold(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
            extra,
        }
    }

    fn from_screen(screen: &vt100::Screen, extra: u8) -> Self {
        Self {
            fg: screen.fgcolor(),
            bg: screen.bgcolor(),
            bold: screen.bold(),
            italic: screen.italic(),
            underline: screen.underline(),
            inverse: screen.inverse(),
            extra,
        }
    }

    fn write_diff(self, out: &mut Vec<u8>, prev: Self) {
        if self == prev {
            return;
        }
        if self == Self::default() {
            out.extend_from_slice(b"\x1b[m");
            return;
        }
        let mut codes: Vec<String> = Vec::new();
        let prev_dim = (prev.extra & EXTRA_DIM) != 0;
        let cur_dim = (self.extra & EXTRA_DIM) != 0;
        let prev_strike = (prev.extra & EXTRA_STRIKE) != 0;
        let cur_strike = (self.extra & EXTRA_STRIKE) != 0;

        if (prev.bold && !self.bold) || (prev_dim && !cur_dim) {
            codes.push("22".into());
            if self.bold {
                codes.push("1".into());
            }
            if cur_dim {
                codes.push("2".into());
            }
        } else {
            if !prev.bold && self.bold {
                codes.push("1".into());
            }
            if !prev_dim && cur_dim {
                codes.push("2".into());
            }
        }
        if prev.italic != self.italic {
            codes.push(if self.italic { "3" } else { "23" }.into());
        }
        if prev.underline != self.underline {
            codes.push(if self.underline { "4" } else { "24" }.into());
        }
        if prev.inverse != self.inverse {
            codes.push(if self.inverse { "7" } else { "27" }.into());
        }
        if prev_strike != cur_strike {
            codes.push(if cur_strike { "9" } else { "29" }.into());
        }
        if prev.fg != self.fg {
            push_sgr_color(&mut codes, self.fg, true);
        }
        if prev.bg != self.bg {
            push_sgr_color(&mut codes, self.bg, false);
        }
        if !codes.is_empty() {
            out.extend_from_slice(format!("\x1b[{}m", codes.join(";")).as_bytes());
        }
    }
}

fn push_sgr_color(codes: &mut Vec<String>, color: vt100::Color, fg: bool) {
    match color {
        vt100::Color::Default => codes.push(if fg { "39" } else { "49" }.into()),
        vt100::Color::Idx(idx) if idx < 8 => {
            codes.push((if fg { 30 } else { 40 } + u16::from(idx)).to_string());
        }
        vt100::Color::Idx(idx) if idx < 16 => {
            codes.push((if fg { 90 } else { 100 } + u16::from(idx - 8)).to_string());
        }
        vt100::Color::Idx(idx) => {
            codes.push(format!("{};5;{idx}", if fg { 38 } else { 48 }));
        }
        vt100::Color::Rgb(r, g, b) => {
            codes.push(format!("{};2;{r};{g};{b}", if fg { 38 } else { 48 }));
        }
    }
}

/// Format a live screen snapshot that preserves `EXTRA_DIM` / `EXTRA_STRIKE`,
/// ZWJ / skin-tone grapheme clusters, wrapped-line flags, cursor visibility,
/// and input modes — and emits width-2 `unicode-width 0.2` / VS16 emojis
/// cleanly without doubling their continuation space on attach.
pub(crate) fn format_screen_state(screen: &vt100::Screen, inline: &InlineScrollback) -> Vec<u8> {
    let (rows, cols) = screen.size();
    if rows == 0 || cols == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b[m\x1b[2J");

    let default_attrs = SnapshotAttrs::default();
    let mut prev_attrs = default_attrs;
    let mut prev_pos: (u16, u16) = (0, 0);
    let mut prev_row_wrapped = false;

    for row in 0..rows {
        let mut col = 0u16;
        if prev_row_wrapped {
            let first_blank = screen.cell(row, 0).is_none_or(|c| {
                !c.has_contents()
                    && SnapshotAttrs::from_cell(c, inline.extra_attrs(0, row, 0)) == default_attrs
            });
            if first_blank && prev_pos == (row - 1, cols) {
                default_attrs.write_diff(&mut out, prev_attrs);
                prev_attrs = default_attrs;
                out.extend_from_slice(b" \x08\x1b[1X");
                prev_pos = (row, 0);
            }
        }
        while col < cols {
            let Some(cell) = screen.cell(row, col) else {
                col += 1;
                continue;
            };
            if cell.is_wide_continuation() {
                col += 1;
                continue;
            }
            let extra = inline.extra_attrs(0, row, col);
            let attrs = SnapshotAttrs::from_cell(cell, extra);
            let override_g = inline.grapheme_override(0, row, col);
            let has_contents = override_g.is_some() || cell.has_contents();

            if !has_contents && attrs == default_attrs {
                col += 1;
                continue;
            }

            if has_contents {
                let contents = match override_g {
                    Some(g) => std::borrow::Cow::Borrowed(g),
                    None => std::borrow::Cow::Owned(cell.contents()),
                };
                let next_blank = col + 1 < cols
                    && screen.cell(row, col + 1).is_none_or(|next| {
                        let c = next.contents();
                        c.is_empty() || c == " "
                    });
                let v2_wide =
                    !cell.is_wide() && next_blank && UnicodeWidthStr::width(contents.as_ref()) == 2;
                let width: u16 = if cell.is_wide() || v2_wide { 2 } else { 1 };

                let natural_wrap =
                    prev_row_wrapped && col == 0 && prev_pos == (row.saturating_sub(1), cols);
                if !natural_wrap && prev_pos != (row, col) {
                    out.extend_from_slice(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
                }
                attrs.write_diff(&mut out, prev_attrs);
                prev_attrs = attrs;
                out.extend_from_slice(contents.as_bytes());
                prev_pos = (row, col.saturating_add(width));
                col += width;
            } else {
                // Contiguous run of blank cells sharing identical non-default
                // attributes (e.g. colored background): emit one ECH.
                let start_col = col;
                while col < cols {
                    let Some(c) = screen.cell(row, col) else {
                        break;
                    };
                    if c.has_contents()
                        || c.is_wide_continuation()
                        || inline.grapheme_override(0, row, col).is_some()
                    {
                        break;
                    }
                    let c_attrs = SnapshotAttrs::from_cell(c, inline.extra_attrs(0, row, col));
                    if c_attrs != attrs {
                        break;
                    }
                    col += 1;
                }
                let run = col - start_col;
                if prev_pos != (row, start_col) {
                    out.extend_from_slice(
                        format!("\x1b[{};{}H", row + 1, start_col + 1).as_bytes(),
                    );
                }
                attrs.write_diff(&mut out, prev_attrs);
                prev_attrs = attrs;
                out.extend_from_slice(format!("\x1b[{run}X").as_bytes());
                prev_pos = (row, start_col);
            }
        }
        prev_row_wrapped = screen.row_wrapped(row);
    }

    let final_attrs = SnapshotAttrs::from_screen(screen, inline.cur_extra());
    final_attrs.write_diff(&mut out, prev_attrs);
    let (cur_row, cur_col) = screen.cursor_position();
    out.extend_from_slice(
        format!(
            "\x1b[{};{}H",
            cur_row.min(rows - 1) + 1,
            cur_col.min(cols - 1) + 1
        )
        .as_bytes(),
    );
    out.extend_from_slice(&screen.input_mode_formatted());
    if screen.hide_cursor() {
        out.extend_from_slice(b"\x1b[?25l");
    } else {
        out.extend_from_slice(b"\x1b[?25h");
    }
    out
}

/// Render `stream` — a session's older raw output — into bytes that refill an
/// attaching emulator's scrollback with the lines that scrolled off it.
///
/// The caller replays the newest raw output itself to repaint the screen, so
/// `stream` must stop where that replay begins: everything still on screen at
/// that point is the replay's to redraw, and everything above it comes back as
/// the rendered rows returned here. Feeding those rows to a fresh emulator ahead
/// of the replay leaves it with the same history a terminal that had watched the
/// whole session would hold.
///
/// Kept under `#[cfg(test)]`: an attach no longer seeds scrollback (it sends
/// the live snapshot and pages history on demand), so nothing in the product
/// calls this any more — its tests are the only reason it stays.
#[cfg(test)]
pub(crate) fn render_scrollback_seed(
    stream: impl Read,
    columns: u16,
    rows: u16,
    keep: usize,
) -> Result<Vec<u8>> {
    let columns = columns.max(20);
    let rows = rows.max(5);
    let keep = keep.min(SCROLLBACK_SEED_ROWS_LIMIT);
    if keep == 0 {
        return Ok(Vec::new());
    }
    let (mut parser, inline) = replay_history(stream, columns, rows, keep)?;
    if parser.screen().alternate_screen() {
        // vt100 only reaches the scrollback of the grid it is showing, and a
        // full-screen app is drawn on one that has none. Step off it so the
        // history underneath is what gets seeded; the client's own replay of
        // the newest raw output repaints the app over it.
        parser.process(b"\x1b[?1049l");
    }
    let (cursor_row, cursor_column) = parser.screen().cursor_position();
    let input_modes = parser.screen().input_mode_formatted();
    // Growing the screen below resizes its rows, and vt100 drops a row's wrap
    // flag whenever it is resized, so read them off while they are still set.
    let screen_wraps: Vec<bool> = (0..rows)
        .map(|row| parser.screen().row_wrapped(row))
        .collect();
    parser.set_scrollback(usize::MAX);
    let depth = parser.screen().scrollback();
    if depth == 0 {
        // Nothing has scrolled off yet, so the raw output the client is about
        // to replay is the whole session and this would only repeat it.
        return Ok(Vec::new());
    }

    // vt100 0.15 reads rows past the first screenful of scrollback through a
    // subtraction that underflows, so grow the screen to span the buffer and
    // the screen at once before asking for them. Taking both together is also
    // what keeps a line that wrapped across their boundary in one piece. This
    // emulator is discarded here, and rows that already scrolled off are never
    // reflowed by a resize.
    let tall = u16::try_from(depth)
        .unwrap_or(u16::MAX)
        .saturating_add(rows);
    parser.set_size(tall, columns);
    parser.set_scrollback(depth);
    let deep = parser.screen();
    let mut seed = b"\x1b[r\x1b[m\x1b[2J\x1b[H".to_vec();
    let mut wrapped = false;
    for (index, row) in deep
        .rows_formatted(0, columns)
        .take(depth + usize::from(rows))
        .enumerate()
    {
        // A line the agent ran off the right edge has to run off the client's
        // edge too. Its continuation is rendered assuming the cursor arrived
        // there by wrapping, so breaking the line here would misplace that
        // text and split one line into two.
        if index > 0 && !wrapped {
            seed.extend_from_slice(b"\r\n");
        }
        wrapped = match index.checked_sub(depth) {
            Some(screen_row) => screen_wraps.get(screen_row).copied().unwrap_or(false),
            None => u16::try_from(index).is_ok_and(|row| deep.row_wrapped(row)),
        };
        seed.extend_from_slice(&row);
        // Every row is rendered as if the terminal started it with default
        // attributes, so leave it that way for the next one.
        seed.extend_from_slice(b"\x1b[m");
    }
    // The last screenful written is the screen the session left off on, and
    // everything above it scrolled into history on the way past. Agents redraw
    // only what changed, so handing over that screen rather than a blank one
    // is what keeps the replay from papering history with its gaps.
    seed.extend_from_slice(&input_modes);
    if let Some(region) = inline.region_sequence() {
        // Installing a region homes the cursor, so put it back afterwards.
        seed.extend_from_slice(region.as_bytes());
    }
    seed.extend_from_slice(format!("\x1b[{};{}H", cursor_row + 1, cursor_column + 1).as_bytes());
    Ok(seed)
}

/// Replay `stream` into a throwaway emulator that keeps `keep` rows of
/// scrollback, seeded with `seed` (active terminal modes from earlier bytes of
/// the capture before the replay window opened), so its rendered rows can be
/// read back afterwards.
#[cfg(any(unix, test))]
fn replay_history_with_seed(
    seed: &[u8],
    mut stream: impl Read,
    columns: u16,
    rows: u16,
    keep: usize,
) -> Result<(vt100::Parser, InlineScrollback)> {
    let mut parser = vt100::Parser::new(rows, columns, keep);
    let mut inline = InlineScrollback::default();
    if !seed.is_empty() {
        inline.process(&mut parser, seed);
    }
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => inline.process(&mut parser, &buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("failed to read session history"),
        }
    }
    Ok((parser, inline))
}

#[cfg(test)]
fn replay_history(
    stream: impl Read,
    columns: u16,
    rows: u16,
    keep: usize,
) -> Result<(vt100::Parser, InlineScrollback)> {
    replay_history_with_seed(&[], stream, columns, rows, keep)
}

/// Accumulated terminal mode state scanned across a prefix of a raw `.ansi`
/// capture file (`0 .. start`) before a bounded tail replay window opens.
///
/// Full-screen TUIs (`agy`, Claude Code, OpenCode, `vim`, `less`) emit
/// `\x1b[?1049h` and mouse/paste/focus modes once at startup and never repeat
/// them on differential redraws or `SIGWINCH`. Scanning the skipped prefix
/// keeps alternate-screen detection, mouse wheel reporting, bracketed paste,
/// and rendered history accurate across daemon upgrades and multi-megabyte
/// session logs.
#[cfg(any(unix, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminalModeSnapshot {
    pub alternate_screen: bool,
    pub application_cursor: bool,
    pub application_keypad: bool,
    pub origin_mode: bool,
    pub auto_wrap: bool,
    pub saved_auto_wrap: bool,
    pub hide_cursor: bool,
    pub mouse_mode: Option<u16>,
    pub mouse_encoding: Option<u16>,
    pub focus_events: bool,
    pub alternate_scroll: Option<bool>,
    pub bracketed_paste: bool,
    pub g0_line_drawing: bool,
    /// Whether any visible graphic output or line feed occurred while on the
    /// primary screen, indicating that primary-screen scrollback may exist
    /// underneath an alternate-screen program.
    pub primary_had_output: bool,
}

#[cfg(any(unix, test))]
impl Default for TerminalModeSnapshot {
    fn default() -> Self {
        Self {
            alternate_screen: false,
            application_cursor: false,
            application_keypad: false,
            origin_mode: false,
            auto_wrap: true,
            saved_auto_wrap: true,
            hide_cursor: false,
            mouse_mode: None,
            mouse_encoding: None,
            focus_events: false,
            alternate_scroll: None,
            bracketed_paste: false,
            g0_line_drawing: false,
            primary_had_output: false,
        }
    }
}

#[cfg(any(unix, test))]
impl TerminalModeSnapshot {
    /// Synthesize a compact, newline-free ANSI escape sequence that places a
    /// fresh `vt100::Parser` + `InlineScrollback` into these exact modes.
    pub(crate) fn to_ansi_seed(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.alternate_screen {
            if !self.saved_auto_wrap {
                out.extend_from_slice(b"\x1b[?7l");
            }
            out.extend_from_slice(b"\x1b[?1049h");
            if self.auto_wrap != self.saved_auto_wrap {
                out.extend_from_slice(if self.auto_wrap {
                    b"\x1b[?7h"
                } else {
                    b"\x1b[?7l"
                });
            }
        } else if !self.auto_wrap {
            out.extend_from_slice(b"\x1b[?7l");
        }
        if self.origin_mode {
            out.extend_from_slice(b"\x1b[?6h");
        }
        if self.application_cursor {
            out.extend_from_slice(b"\x1b[?1h");
        }
        if self.application_keypad {
            out.extend_from_slice(b"\x1b=");
        }
        if self.hide_cursor {
            out.extend_from_slice(b"\x1b[?25l");
        }
        if let Some(mode) = self.mouse_mode {
            out.extend_from_slice(format!("\x1b[?{mode}h").as_bytes());
        }
        if let Some(enc) = self.mouse_encoding {
            out.extend_from_slice(format!("\x1b[?{enc}h").as_bytes());
        }
        if self.focus_events {
            out.extend_from_slice(b"\x1b[?1004h");
        }
        match self.alternate_scroll {
            Some(true) => out.extend_from_slice(b"\x1b[?1007h"),
            Some(false) => out.extend_from_slice(b"\x1b[?1007l"),
            None => {}
        }
        if self.bracketed_paste {
            out.extend_from_slice(b"\x1b[?2004h");
        }
        if self.g0_line_drawing {
            out.extend_from_slice(b"\x1b(0");
        }
        out
    }
}

/// Fast streaming scan of DEC private modes and reset sequences across `stream`.
/// Skips plain ground runs with slice searches for `ESC` (`0x1b`) once primary
/// output presence is settled, scanning multi-megabyte captures in milliseconds.
#[cfg(any(unix, test))]
pub(crate) fn scan_terminal_modes(mut stream: impl Read) -> Result<TerminalModeSnapshot> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ModeScan {
        Ground,
        Escape,
        Charset(u8),
        Csi,
        Str { is_osc: bool },
        StrEscape { is_osc: bool },
    }

    let mut snap = TerminalModeSnapshot::default();
    let mut state = ModeScan::Ground;
    let mut question = false;
    let mut bang = false;
    let mut other_priv = false;
    let mut params: Vec<u16> = Vec::with_capacity(8);
    let mut cur_num: Option<u16> = None;
    let mut buffer = vec![0u8; 64 * 1024];

    loop {
        let read = match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("failed to scan terminal modes"),
        };
        let chunk = &buffer[..read];
        let mut i = 0;
        while i < chunk.len() {
            if state == ModeScan::Ground && (snap.alternate_screen || snap.primary_had_output) {
                match chunk[i..].iter().position(|&b| b == 0x1b) {
                    Some(rel) => {
                        i += rel + 1;
                        state = ModeScan::Escape;
                        continue;
                    }
                    None => break,
                }
            }
            let byte = chunk[i];
            i += 1;
            match state {
                ModeScan::Ground => {
                    if byte == 0x1b {
                        state = ModeScan::Escape;
                    } else if !snap.alternate_screen
                        && (byte == b'\n' || (byte >= 0x20 && byte != 0x7f))
                    {
                        snap.primary_had_output = true;
                    }
                }
                ModeScan::Escape => match byte {
                    b'[' => {
                        question = false;
                        bang = false;
                        other_priv = false;
                        params.clear();
                        cur_num = None;
                        state = ModeScan::Csi;
                    }
                    b']' => state = ModeScan::Str { is_osc: true },
                    b'P' | b'X' | b'^' | b'_' => state = ModeScan::Str { is_osc: false },
                    b'(' | b')' | b'*' | b'+' => state = ModeScan::Charset(byte),
                    b'=' => {
                        snap.application_keypad = true;
                        state = ModeScan::Ground;
                    }
                    b'>' => {
                        snap.application_keypad = false;
                        state = ModeScan::Ground;
                    }
                    b'7' => {
                        snap.saved_auto_wrap = snap.auto_wrap;
                        state = ModeScan::Ground;
                    }
                    b'8' => {
                        snap.auto_wrap = snap.saved_auto_wrap;
                        state = ModeScan::Ground;
                    }
                    b'c' => {
                        snap = TerminalModeSnapshot::default();
                        state = ModeScan::Ground;
                    }
                    _ => state = ModeScan::Ground,
                },
                ModeScan::Charset(target) => {
                    if target == b'(' {
                        snap.g0_line_drawing = byte == b'0';
                    }
                    state = ModeScan::Ground;
                }
                ModeScan::Str { is_osc } => {
                    if byte == 0x1b {
                        state = ModeScan::StrEscape { is_osc };
                    } else if is_osc && byte == 0x07 {
                        state = ModeScan::Ground;
                    }
                }
                ModeScan::StrEscape { is_osc } => {
                    state = match byte {
                        b'\\' => ModeScan::Ground,
                        0x1b => ModeScan::StrEscape { is_osc },
                        _ => ModeScan::Str { is_osc },
                    };
                }
                ModeScan::Csi => match byte {
                    0x1b => {
                        state = ModeScan::Escape;
                    }
                    b'?' if params.is_empty()
                        && cur_num.is_none()
                        && !question
                        && !bang
                        && !other_priv =>
                    {
                        question = true;
                    }
                    b'!' if params.is_empty()
                        && cur_num.is_none()
                        && !question
                        && !bang
                        && !other_priv =>
                    {
                        bang = true;
                    }
                    0x20..=0x2f | 0x3c..=0x3f => {
                        other_priv = true;
                    }
                    b'0'..=b'9' => {
                        let v = cur_num
                            .unwrap_or(0)
                            .saturating_mul(10)
                            .saturating_add(u16::from(byte - b'0'));
                        cur_num = Some(v);
                    }
                    b';' => {
                        if params.len() < 32 {
                            params.push(cur_num.take().unwrap_or(0));
                        } else {
                            cur_num = None;
                        }
                    }
                    b':' => {
                        // Subparameter separator: ignore subparams for mode scanning.
                        other_priv = true;
                    }
                    0x40..=0x7e => {
                        if let Some(n) = cur_num.take()
                            && params.len() < 32
                        {
                            params.push(n);
                        }
                        if bang && !question && !other_priv && byte == b'p' && params.is_empty() {
                            // DECSTR (`CSI ! p`): soft terminal reset.
                            snap.origin_mode = false;
                            snap.auto_wrap = true;
                            snap.g0_line_drawing = false;
                            snap.hide_cursor = false;
                            snap.application_cursor = false;
                        } else if !question && !bang && !other_priv && params.is_empty() {
                            if byte == b's' {
                                snap.saved_auto_wrap = snap.auto_wrap;
                            } else if byte == b'u' {
                                snap.auto_wrap = snap.saved_auto_wrap;
                            }
                        } else if question && !bang && !other_priv && matches!(byte, b'h' | b'l') {
                            let set = byte == b'h';
                            for &mode in &params {
                                match mode {
                                    1 => snap.application_cursor = set,
                                    6 => snap.origin_mode = set,
                                    7 => snap.auto_wrap = set,
                                    25 => snap.hide_cursor = !set,
                                    47 | 1047 | 1049 => {
                                        if set {
                                            if !snap.alternate_screen {
                                                snap.origin_mode = false;
                                            }
                                            snap.alternate_screen = true;
                                            if mode == 1049 {
                                                snap.saved_auto_wrap = snap.auto_wrap;
                                            }
                                        } else {
                                            if snap.alternate_screen {
                                                snap.origin_mode = false;
                                            }
                                            snap.alternate_screen = false;
                                            if mode == 1049 {
                                                snap.auto_wrap = snap.saved_auto_wrap;
                                            }
                                        }
                                    }
                                    1048 => {
                                        if set {
                                            snap.saved_auto_wrap = snap.auto_wrap;
                                        } else {
                                            snap.auto_wrap = snap.saved_auto_wrap;
                                        }
                                    }
                                    9 | 1000 | 1002 | 1003 => {
                                        if set {
                                            snap.mouse_mode = Some(mode);
                                        } else if snap.mouse_mode == Some(mode) {
                                            snap.mouse_mode = None;
                                        }
                                    }
                                    1004 => snap.focus_events = set,
                                    1005 | 1006 => {
                                        if set {
                                            snap.mouse_encoding = Some(mode);
                                        } else if snap.mouse_encoding == Some(mode) {
                                            snap.mouse_encoding = None;
                                        }
                                    }
                                    1007 => snap.alternate_scroll = Some(set),
                                    2004 => snap.bracketed_paste = set,
                                    _ => {}
                                }
                            }
                        }
                        state = ModeScan::Ground;
                    }
                    _ => {}
                },
            }
        }
    }
    Ok(snap)
}

/// Read back every row a replayed emulator holds — its scrollback and its
/// screen — as the rows a terminal would have shown, each with whether it ran
/// on into the row below it.
#[cfg(any(unix, test))]
fn buffered_rows(parser: &mut vt100::Parser, columns: u16, rows: u16) -> Vec<(Vec<u8>, bool)> {
    // Resizing drops every row's wrap flag, so the screen's are read off
    // first, from the grid as it stands and before it is scrolled: vt100 0.15
    // finds a visible row through a subtraction that underflows once the
    // scrollback offset is deeper than the screen is tall. The scrollback's
    // are read off the grown grid, where rows that scrolled off keep the
    // flag they scrolled off with.
    let screen_wraps: Vec<bool> = (0..rows)
        .map(|row| parser.screen().row_wrapped(row))
        .collect();
    parser.set_scrollback(usize::MAX);
    let depth = parser.screen().scrollback();
    // vt100 0.15 reads rows past the first screenful of scrollback through a
    // subtraction that underflows, so grow the screen to span the buffer and
    // the screen at once while bounding total cell allocation and keeping
    // `tall - depth >= rows` so it can never underflow.
    let max_rows = (MAX_REPLAY_CELLS / usize::from(columns.max(1)))
        .clamp(usize::from(rows), usize::from(u16::MAX));
    let depth = depth.min(max_rows.saturating_sub(usize::from(rows)));
    let tall = u16::try_from(depth + usize::from(rows)).unwrap_or(u16::MAX);
    parser.set_size(tall, columns);
    parser.set_scrollback(depth);
    let deep = parser.screen();
    deep.rows_formatted(0, columns)
        .enumerate()
        .map(|(index, row)| {
            let wrapped = match index.checked_sub(depth) {
                Some(screen_row) => screen_wraps.get(screen_row).copied().unwrap_or(false),
                None => u16::try_from(index).is_ok_and(|row| deep.row_wrapped(row)),
            };
            (row, wrapped)
        })
        .collect()
}

/// The widest column any absolute cursor move in `stream` reaches.
///
/// A terminal's history only reconstructs at the width it was written at, and
/// for one kind of program that is not a matter of where lines wrap but of
/// whether the text survives at all. Claude Code lays out every word with
/// `ESC [ <n> G` — cursor character absolute — at columns computed for the pane
/// it had at the time. Replayed on a narrower grid, every column past the edge
/// is clamped onto the last cell, so those words overwrite each other there and
/// what comes back is the first few characters of the line and a single
/// surviving letter at the right margin. Not reflowed, not truncated: destroyed.
///
/// The log says what it needs, so it is asked rather than guessed at: this is
/// the widest column the window addresses, and rendering at least that wide
/// clamps nothing. Rendering wider than a line was written only moves where it
/// would have wrapped, which is a layout difference; rendering narrower loses
/// the text.
///
/// Bounded by [`REPLAY_COLUMNS_LIMIT`], because the number comes out of a log
/// that anything at all may have written into.
#[cfg(any(unix, test))]
pub(crate) fn widest_column(mut stream: impl Read) -> Result<u16> {
    // Only text that follows an absolute move is measured. A program that
    // lets the terminal wrap for it never says how wide it is, and the length
    // of what it printed is the length of a line the terminal was expected to
    // break - counting that would replay ordinary shell output on a grid wide
    // enough to stop it wrapping at all, which moves every line that was
    // correct before. A program that positions its own text does know the
    // width, and what it needs is where its rightmost word ends.
    let mut widest = 0u16;
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum WideScan {
        Ground,
        Escape,
        Csi,
        Str { is_osc: bool },
        StrEscape { is_osc: bool },
    }
    let mut scan = WideScan::Ground;
    let mut parameters: Vec<u16> = Vec::new();
    let mut digits: Option<u16> = None;
    let mut csi_private = false;
    // The column the next printed character will land on, while text is being
    // placed by absolute moves rather than left to wrap.
    let mut placed: Option<u16> = None;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("failed to scan session history"),
        };
        for &byte in &buffer[..read] {
            match scan {
                WideScan::Escape => match byte {
                    b'[' => {
                        parameters.clear();
                        digits = None;
                        csi_private = false;
                        scan = WideScan::Csi;
                    }
                    b']' => scan = WideScan::Str { is_osc: true },
                    b'P' | b'X' | b'^' | b'_' => scan = WideScan::Str { is_osc: false },
                    _ => scan = WideScan::Ground,
                },
                WideScan::Str { is_osc } => {
                    if byte == 0x1b {
                        scan = WideScan::StrEscape { is_osc };
                    } else if is_osc && byte == 0x07 {
                        scan = WideScan::Ground;
                    }
                }
                WideScan::StrEscape { is_osc } => {
                    scan = match byte {
                        b'\\' => WideScan::Ground,
                        0x1b => WideScan::StrEscape { is_osc },
                        _ => WideScan::Str { is_osc },
                    };
                }
                WideScan::Csi => match byte {
                    0x1b => {
                        parameters.clear();
                        digits = None;
                        csi_private = false;
                        scan = WideScan::Escape;
                    }
                    b'0'..=b'9' => {
                        let held = digits.unwrap_or(0);
                        digits = Some(
                            held.saturating_mul(10)
                                .saturating_add(u16::from(byte - b'0')),
                        );
                    }
                    b';' => {
                        if parameters.len() < 16 {
                            parameters.push(digits.take().unwrap_or(0));
                        } else {
                            digits = None;
                        }
                    }
                    0x3c..=0x3f | 0x20..=0x2f => {
                        csi_private = true;
                    }
                    0x40..=0x7e => {
                        if parameters.len() < 16 {
                            parameters.push(digits.take().unwrap_or(0));
                        }
                        if !csi_private {
                            let column = match byte {
                                b'G' | b'`' => parameters.first().copied(),
                                b'H' | b'f' => parameters.get(1).copied(),
                                _ => None,
                            };
                            if let Some(column) = column.filter(|column| *column > 0) {
                                placed = Some(column.min(REPLAY_COLUMNS_LIMIT));
                                widest = widest.max(column.min(REPLAY_COLUMNS_LIMIT));
                            }
                        }
                        parameters.clear();
                        digits = None;
                        csi_private = false;
                        scan = WideScan::Ground;
                    }
                    _ => {}
                },
                WideScan::Ground => match byte {
                    0x1b => scan = WideScan::Escape,
                    b'\r' | b'\n' => placed = None,
                    byte if byte < 0x20 || byte == 0x7f || (byte & 0xc0) == 0x80 => {}
                    _ => {
                        if let Some(column) = placed {
                            widest = widest.max(column);
                            placed = Some(column.saturating_add(1).min(REPLAY_COLUMNS_LIMIT));
                        }
                    }
                },
            }
        }
    }
    Ok(widest)
}

/// The widest grid a history read will build, however wide the log asks for.
/// A column is a number read out of a file that any program may have written
/// into, and a grid is allocated per row, so it is not something to take on
/// trust.
pub const REPLAY_COLUMNS_LIMIT: u16 = 1000;

/// Marks a rendered row that ran off the right edge and carried on in the row
/// under it. It is an application program command, which every emulator and
/// [`crate::ui`]'s own painter discard unseen, so a page carrying it draws the
/// same as one without; a reader laying the page out as text joins the two
/// rows back into the one line the program wrote.
pub const WRAPPED_ROW_MARK: &[u8] = b"\x1b_wrap\x1b\\";

/// What [`render_history_page`] hands back.
#[cfg(any(unix, test))]
pub(crate) struct RenderedPage {
    /// The rows, newline-separated, each reset to default attributes at its
    /// end and carrying [`WRAPPED_ROW_MARK`] when it wraps into the next.
    pub page: Vec<u8>,
    /// How many rows the render reached in all: its scrollback plus the screen.
    pub total: usize,
    /// The offset it could honour — the caller only gets as far back as the
    /// window it handed over reaches.
    pub offset_from_bottom: usize,
    /// Whether the session was on the alternate screen when the log ended,
    /// which is a full-screen program holding the whole terminal: nothing it
    /// draws ever scrolls into history.
    pub alternate_screen: bool,
}

/// Where a page's offsets are counted from.
#[cfg(any(unix, test))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Anchor {
    /// The bottom row of the grid, blank or not: the unit an attached emulator
    /// scrolls in, so a client paging out of its own buffer lands on the row
    /// it expects.
    Grid,
    /// The last row anything was drawn on. A program that paints the top of a
    /// tall grid and leaves the rest blank — Codex's welcome box on an
    /// eighty-row pane — puts its whole picture above a page counted from the
    /// grid's bottom, and a reader asking for the last thirty rows gets thirty
    /// blanks.
    Drawn,
}

/// Render `stream` — the tail of a session's raw output — into the rows a
/// terminal would have shown, and return the `wanted` of them that end
/// `offset_from_bottom` rows above the newest.
///
/// A raw log line is a redraw instruction, not a line of the terminal: agents
/// repaint whole screens, so slicing the log by lines shows fragments of paint
/// rather than what was on screen. Reading history back in rows also keeps it
/// in the unit an attached emulator scrolls in, so a client can page out of its
/// own buffer and into these without the view jumping somewhere unrelated.
///
/// Returns the rows, how many the render reached in all (its scrollback plus
/// the screen), and the offset it could honour — the caller only gets as far
/// back as the window it handed over reaches.
#[cfg(test)]
pub(crate) fn render_history_rows(
    stream: impl Read,
    columns: u16,
    rows: u16,
    offset_from_bottom: usize,
    wanted: usize,
) -> Result<(Vec<u8>, usize, usize)> {
    let page = render_history_page(
        stream,
        columns,
        rows,
        offset_from_bottom,
        wanted,
        Anchor::Grid,
    )?;
    Ok((page.page, page.total, page.offset_from_bottom))
}

/// [`render_history_rows`], counted from `anchor`, with what else the render
/// learned about the session on the way.
#[cfg(test)]
pub(crate) fn render_history_page(
    stream: impl Read,
    columns: u16,
    rows: u16,
    offset_from_bottom: usize,
    wanted: usize,
    anchor: Anchor,
) -> Result<RenderedPage> {
    render_history_page_with_seed(
        &[],
        stream,
        columns,
        rows,
        offset_from_bottom,
        wanted,
        anchor,
    )
}

#[cfg(any(unix, test))]
pub(crate) fn render_history_page_with_seed(
    seed: &[u8],
    stream: impl Read,
    columns: u16,
    rows: u16,
    offset_from_bottom: usize,
    wanted: usize,
    anchor: Anchor,
) -> Result<RenderedPage> {
    let columns = columns.max(20);
    let rows = rows.max(5);
    let wanted = wanted.max(1);
    // Counting from the last drawn row can put a whole blank screen between
    // the page and the grid's bottom, so keep that much more scrollback.
    let keep = offset_from_bottom
        .saturating_add(wanted)
        .saturating_add(match anchor {
            Anchor::Grid => 0,
            Anchor::Drawn => usize::from(rows),
        });
    let (mut parser, _) = replay_history_with_seed(seed, stream, columns, rows, keep)?;
    // An agent that draws on the alternate screen leaves the primary grid
    // holding only what ran before it opened. Its screen *is* the newest
    // history, so read it off first and step off afterwards to reach what
    // scrolled by underneath; rendering the primary alone hands back a
    // screenful of blanks.
    let alternate_screen = parser.screen().alternate_screen();
    let mut rendered = if alternate_screen {
        let application: Vec<(Vec<u8>, bool)> = {
            let screen = parser.screen();
            screen
                .rows_formatted(0, columns)
                .enumerate()
                .map(|(row, bytes)| {
                    (
                        bytes,
                        u16::try_from(row).is_ok_and(|row| screen.row_wrapped(row)),
                    )
                })
                .collect()
        };
        parser.process(b"\x1b[?1049l");
        let mut history = buffered_rows(&mut parser, columns, rows);
        // The primary screen was left mid-page when the app opened, so drop the
        // blanks below it rather than pushing the app down by a screenful.
        while history.last().is_some_and(|(row, _)| row.is_empty()) {
            history.pop();
        }
        history.extend(application);
        history
    } else {
        buffered_rows(&mut parser, columns, rows)
    };
    // How far up a page may end. Counted from the grid it is the scrollback
    // depth: an emulator scrolls its screen up over the history and never
    // past it, so the last page is the screen with the whole history above.
    // Counted from the drawing the pages are the reader's, and the reader
    // wants them to tile — the next page starts where this one ended — so a
    // page may end anywhere down to the top row, and one asked for from past
    // the top comes back short rather than sliding down over its neighbour.
    let reach = match anchor {
        Anchor::Grid => usize::from(rows),
        Anchor::Drawn => {
            while rendered.last().is_some_and(|(row, _)| row.is_empty()) {
                rendered.pop();
            }
            1
        }
    };
    let total = rendered.len();
    let actual_offset = offset_from_bottom.min(total.saturating_sub(reach));
    let end = total - actual_offset;
    let start = end.saturating_sub(wanted);
    let mut page = Vec::new();
    for (index, (row, wrapped)) in rendered.iter().take(end).enumerate().skip(start) {
        if index > start {
            page.push(b'\n');
        }
        page.extend_from_slice(row);
        // Every row is rendered as if the terminal started it with default
        // attributes, so leave it that way for the next one.
        page.extend_from_slice(b"\x1b[m");
        if *wrapped {
            page.extend_from_slice(WRAPPED_ROW_MARK);
        }
    }
    Ok(RenderedPage {
        page,
        total,
        offset_from_bottom: actual_offset,
        alternate_screen,
    })
}

/// Whether a page from [`render_history_rows`] has anything drawn on it.
///
/// Rows come back carrying their attributes, so a page of blank rows is not an
/// empty one: it is a separator and a reset per row and nothing else. A caller
/// asking whether a replay reconstructed a screen at all has to look past
/// those, which means stepping over the escapes rather than trimming them off.
#[cfg(any(unix, test))]
pub(crate) fn page_has_content(page: &[u8]) -> bool {
    let mut rest = page;
    while let Some((byte, tail)) = rest.split_first() {
        if *byte == 0x1b {
            rest = past_escape(tail);
        } else if byte.is_ascii_whitespace() {
            rest = tail;
        } else {
            return true;
        }
    }
    false
}

/// What follows the escape sequence whose bytes after the `ESC` are `body`.
///
/// A control sequence runs to its final byte and anything else is two bytes
/// long; neither leaves a mark on the screen, so the only question here is
/// where the next byte that might is.
#[cfg(any(unix, test))]
fn past_escape(body: &[u8]) -> &[u8] {
    let Some((introducer, rest)) = body.split_first() else {
        return body;
    };
    if *introducer == b'_' {
        // An application program command runs to its string terminator.
        return match rest.windows(2).position(|pair| pair == b"\x1b\\") {
            Some(end) => &rest[end + 2..],
            None => &[],
        };
    }
    if *introducer != b'[' {
        return rest;
    }
    match rest.iter().position(|byte| (0x40..=0x7e).contains(byte)) {
        Some(final_byte) => &rest[final_byte + 1..],
        // An unterminated sequence runs off the end of the page, so there is
        // nothing after it to find.
        None => &[],
    }
}

/// [`past_escape`], for a test elsewhere in the crate that reads pages back.
/// That test lives in the daemon, which only Unix builds, so off Unix this
/// would be dead code and clippy's `-D warnings` says so.
#[cfg(all(test, unix))]
pub(crate) fn past_escape_for_test(body: &[u8]) -> &[u8] {
    past_escape(body)
}

/// What [`TerminalSession::recording`] was asked to send to its program.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestTerminalSender(mpsc::Sender<TerminalEvent>);

#[cfg(test)]
impl TestTerminalSender {
    pub(crate) fn send(&self, bytes: Vec<u8>) -> std::result::Result<(), ()> {
        self.0.send(TerminalEvent::Output(bytes)).map_err(|_| ())
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct RecordedInput(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl RecordedInput {
    pub(crate) fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

#[cfg(test)]
impl Write for RecordedInput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The first of `screen`'s rows a pane `height` rows tall shows.
///
/// An emulator is never given fewer than five rows, whatever the pane has
/// room for, so a pane in a window eight or nine rows tall cannot show its
/// whole grid. Its top rows are the oldest; the newest, and the prompt with
/// the cursor on it, are at the bottom. So the pane shows the rows that end
/// at the cursor's, and stays at the top only while the cursor is up there.
/// Zero whenever the grid fits, which is every pane of a usable size.
pub(crate) fn view_top(screen: &vt100::Screen, height: u16) -> u16 {
    let (rows, _) = screen.size();
    if height == 0 || rows <= height {
        return 0;
    }
    // Scrolled back, the live rows sit lower in the view by as many rows as
    // it has moved up.
    let offset = u16::try_from(screen.scrollback()).unwrap_or(u16::MAX);
    let (cursor_row, _) = screen.cursor_position();
    (cursor_row.saturating_add(offset).saturating_add(1))
        .saturating_sub(height)
        .min(rows - height)
}

pub(crate) fn resize_parser(parser: &mut vt100::Parser, height: u16, width: u16) -> u16 {
    let (previous_height, previous_width) = parser.screen().size();
    let mut scrolled_primary = 0u16;
    if height < previous_height && !parser.screen().alternate_screen() {
        // `set_size` truncates the tail when the height shrinks, which would
        // drop the newest lines. A real terminal keeps the bottom of what was
        // drawn and the cursor on the line it was on, so scroll just enough of
        // the top into scrollback for the lower of those two to fit; `set_size`
        // then drops the blanks left below. The program goes on writing
        // relative to where it left the cursor, so the cursor moves up with
        // its line rather than to the top of the screen, and the rows that
        // leave the top are history rather than lost. The scroll region is
        // reset so the scroll spans the whole grid, which is the only scroll
        // vt100 records, and is also the region a resized screen should have.
        // In alt-screen mode the TUI draws from the top, so the default
        // top-anchored truncation is already correct.
        let excess = shrink_excess(parser, height);
        if excess > 0 {
            scrolled_primary = excess;
            use std::fmt::Write as _;
            let (cursor_row, cursor_column) = parser.screen().cursor_position();
            let mut sequence = String::new();
            let _ = write!(
                sequence,
                "\x1b[r\x1b[{excess}S\x1b[{};{}H",
                cursor_row.saturating_sub(excess) + 1,
                cursor_column + 1
            );
            parser.process(sequence.as_bytes());
        }
    }
    if width < previous_width {
        let saved_scrollback = parser.screen().scrollback();
        let alternate = parser.screen().alternate_screen();
        scrub_shrink_boundary(parser, previous_height, width);
        if alternate {
            // Also protect the underlying primary grid when shrinking on alt.
            parser.process(b"\x1b[?47l");
            scrub_shrink_boundary(parser, previous_height, width);
            parser.process(b"\x1b[?47h");
        }
        if saved_scrollback > 0 {
            parser.set_scrollback(saved_scrollback);
        }
    }
    parser.set_size(height, width);
    scrolled_primary
}

/// How many rows have to leave the top of a primary screen shrinking to
/// `height` rows: enough that both the cursor and the last row anything was
/// drawn on still fit, and never so many that the cursor's own line goes.
fn shrink_excess(parser: &mut vt100::Parser, height: u16) -> u16 {
    // Read the grid the program is drawing on, not the history a person may
    // have scrolled the view back to.
    let offset = parser.screen().scrollback();
    parser.set_scrollback(0);
    let screen = parser.screen();
    let (rows, columns) = screen.size();
    let (cursor_row, _) = screen.cursor_position();
    let drawn = (0..rows)
        .rev()
        .find(|&row| {
            (0..columns).any(|column| {
                screen.cell(row, column).is_some_and(|cell| {
                    cell.has_contents() || cell.bgcolor() != vt100::Color::Default
                })
            })
        })
        .unwrap_or(0);
    let excess = (cursor_row.max(drawn) + 1)
        .saturating_sub(height)
        .min(cursor_row);
    parser.set_scrollback(offset);
    excess
}

/// Clear every wide glyph the new right edge is about to cut in half, on the
/// grid the parser is drawing on.
///
/// Only those: the cell under the edge is otherwise a character that still
/// fits, and an agent that redraws only what changed would never put it back.
/// A reattach widens the grid a column and narrows it again to make the agent
/// repaint, so wiping the column every time took the last character off every
/// row the agent left alone. The erase is made in default attributes, so a
/// colour the agent had active at that moment is not painted down the edge,
/// and the agent's own attributes are put back afterwards.
fn scrub_shrink_boundary(parser: &mut vt100::Parser, rows: u16, new_width: u16) {
    use std::fmt::Write as _;

    if new_width == 0 {
        return;
    }
    let offset = parser.screen().scrollback();
    parser.set_scrollback(0);
    let screen = parser.screen();
    let cut: Vec<u16> = (0..rows)
        .filter(|&row| {
            screen
                .cell(row, new_width - 1)
                .is_some_and(|cell| cell.is_wide())
        })
        .collect();
    if !cut.is_empty() {
        let (cursor_row, cursor_col) = screen.cursor_position();
        let attributes = screen.attributes_formatted();
        let mut sequence = String::with_capacity(cut.len() * 12 + 16);
        sequence.push_str("\x1b[m");
        for row in cut {
            let _ = write!(sequence, "\x1b[{};{new_width}H\x1b[X", row + 1);
        }
        let _ = write!(
            sequence,
            "\x1b[{};{}H",
            cursor_row.saturating_add(1),
            cursor_col
                .min(new_width.saturating_sub(1))
                .saturating_add(1)
        );
        parser.process(sequence.as_bytes());
        parser.process(&attributes);
    }
    parser.set_scrollback(offset);
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let Some(child) = self.child.as_mut() else {
            return;
        };
        debug::log(
            "pty",
            format!(
                "dropping attached client child_pid={:?}",
                child.process_id()
            ),
        );
        let _ = child.kill();
        let _ = child.wait();
        debug::log("pty", "attached client stopped");
    }
}

fn encode_key(key: KeyEvent, application_cursor: bool) -> Option<Vec<u8>> {
    // Alt travels the way a terminal sends Meta, as an ESC in front, on every
    // key that has no modified form of its own. However the dashboard's own
    // terminal sends Alt+Backspace - as ESC DEL, or as a key report with Alt
    // in it - it arrives here as Backspace with Alt held, and sending only the
    // DEL deleted a character where a shell, Claude Code and Codex all delete
    // a word.
    let meta: &[u8] = if key.modifiers.contains(KeyModifiers::ALT) {
        b"\x1b"
    } else {
        b""
    };
    if let KeyCode::Char(character) = key.code {
        // AltGr is Ctrl and Alt held together, and on Windows that is exactly
        // how the console reports it: `@` on a German keyboard arrives as
        // Ctrl+Alt+@, which read as Ctrl+@ is a NUL, and `[` read as Ctrl+[ an
        // Escape. A real Ctrl+Alt chord names a letter or a digit; anything
        // else that comes with both held is the character AltGr typed.
        if key
            .modifiers
            .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && !character.is_ascii_alphanumeric()
            && character != ' '
        {
            let mut encoded = [0; 4];
            return Some(character.encode_utf8(&mut encoded).as_bytes().to_vec());
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            let lower = character.to_ascii_lowercase();
            // The digits are where a terminal's control bytes 0x1c to 0x1f come
            // back as: crossterm reads the byte Ctrl+\ sends as Ctrl+4, and
            // Ctrl+_ (Ctrl+/ on most keyboards) as Ctrl+7. A terminal that
            // reports keys unambiguously sends Ctrl+/ as itself.
            let byte = match lower {
                '@' | ' ' | '2' => 0,
                'a'..='z' => lower as u8 - b'a' + 1,
                '[' | '3' => 27,
                '\\' | '4' => 28,
                ']' | '5' => 29,
                '^' | '6' => 30,
                '_' | '/' | '7' => 31,
                '?' | '8' => 127,
                _ => return None,
            };
            return Some([meta, &[byte]].concat());
        }
        let mut encoded = [0; 4];
        return Some([meta, character.encode_utf8(&mut encoded).as_bytes()].concat());
    }

    let modifiers = xterm_modifier(key.modifiers);
    let sequence = match key.code {
        KeyCode::Esc | KeyCode::Backspace | KeyCode::Tab
            if key.modifiers.contains(KeyModifiers::ALT) =>
        {
            let base = match key.code {
                KeyCode::Esc => "\x1b",
                KeyCode::Backspace => "\x7f",
                _ => "\t",
            };
            format!("\x1b{base}")
        }
        KeyCode::Enter
            if key
                .modifiers
                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
        {
            // Ctrl-J is the portable terminal newline used by Codex, Claude,
            // and shells without triggering their normal Enter submission.
            "\n".into()
        }
        KeyCode::Enter => "\r".into(),
        KeyCode::Esc => "\x1b".into(),
        KeyCode::Backspace if key.modifiers.contains(KeyModifiers::CONTROL) => "\x08".into(),
        KeyCode::Backspace => "\x7f".into(),
        KeyCode::Tab => "\t".into(),
        KeyCode::BackTab => "\x1b[Z".into(),
        KeyCode::Up => cursor_sequence('A', modifiers, application_cursor),
        KeyCode::Down => cursor_sequence('B', modifiers, application_cursor),
        KeyCode::Right => cursor_sequence('C', modifiers, application_cursor),
        KeyCode::Left => cursor_sequence('D', modifiers, application_cursor),
        KeyCode::Home => cursor_sequence('H', modifiers, application_cursor),
        KeyCode::End => cursor_sequence('F', modifiers, application_cursor),
        KeyCode::Insert => tilde_sequence(2, modifiers),
        KeyCode::Delete => tilde_sequence(3, modifiers),
        KeyCode::PageUp => tilde_sequence(5, modifiers),
        KeyCode::PageDown => tilde_sequence(6, modifiers),
        KeyCode::F(number) => function_sequence(number, modifiers)?,
        _ => return None,
    };
    Some(sequence.into_bytes())
}

fn xterm_modifier(modifiers: KeyModifiers) -> u8 {
    1 + u8::from(modifiers.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(modifiers.contains(KeyModifiers::ALT))
        + 4 * u8::from(modifiers.contains(KeyModifiers::CONTROL))
}

fn cursor_sequence(final_byte: char, modifier: u8, application_cursor: bool) -> String {
    if modifier == 1 {
        format!(
            "\x1b{}{final_byte}",
            if application_cursor { 'O' } else { '[' }
        )
    } else {
        format!("\x1b[1;{modifier}{final_byte}")
    }
}

/// The bytes an application expects for `event`, or None when it did not ask to
/// hear about that kind of event.
fn mouse_report(
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
    event: MouseEvent,
    column: u16,
    row: u16,
) -> Option<Vec<u8>> {
    use vt100::{MouseProtocolEncoding, MouseProtocolMode};

    if mode == MouseProtocolMode::None {
        return None;
    }
    let (button, release) = match event.kind {
        MouseEventKind::Down(button) => (mouse_button(button), false),
        MouseEventKind::Up(button) if mode != MouseProtocolMode::Press => {
            (mouse_button(button), true)
        }
        MouseEventKind::Drag(button)
            if matches!(
                mode,
                MouseProtocolMode::ButtonMotion | MouseProtocolMode::AnyMotion
            ) =>
        {
            (mouse_button(button) + 32, false)
        }
        MouseEventKind::Moved if mode == MouseProtocolMode::AnyMotion => (35, false),
        // Wheel events are reported as buttons 64-67 and are never released.
        // Without them a pager or editor inside the pane cannot scroll at all,
        // because the wheel would only move Muxloom's own scrollback over it.
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
        _ => return None,
    };
    let mut code = button + mouse_modifier(event.modifiers);
    if release && encoding != MouseProtocolEncoding::Sgr {
        code = 3 + mouse_modifier(event.modifiers);
    }
    let x = column.saturating_add(1);
    let y = row.saturating_add(1);
    Some(match encoding {
        MouseProtocolEncoding::Sgr => {
            format!("\x1b[<{};{x};{y}{}", code, if release { 'm' } else { 'M' }).into_bytes()
        }
        MouseProtocolEncoding::Default => vec![
            0x1b,
            b'[',
            b'M',
            code.saturating_add(32),
            x.min(223) as u8 + 32,
            y.min(223) as u8 + 32,
        ],
        MouseProtocolEncoding::Utf8 => {
            let mut bytes = b"\x1b[M".to_vec();
            push_utf8_codepoint(&mut bytes, u32::from(code) + 32);
            push_utf8_codepoint(&mut bytes, u32::from(x) + 32);
            push_utf8_codepoint(&mut bytes, u32::from(y) + 32);
            bytes
        }
    })
}

fn mouse_button(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

fn mouse_modifier(modifiers: KeyModifiers) -> u8 {
    4 * u8::from(modifiers.contains(KeyModifiers::SHIFT))
        + 8 * u8::from(modifiers.contains(KeyModifiers::ALT))
        + 16 * u8::from(modifiers.contains(KeyModifiers::CONTROL))
}

fn push_utf8_codepoint(output: &mut Vec<u8>, value: u32) {
    if let Some(character) = char::from_u32(value) {
        let mut encoded = [0; 4];
        output.extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
    }
}

fn tilde_sequence(code: u8, modifier: u8) -> String {
    if modifier == 1 {
        format!("\x1b[{code}~")
    } else {
        format!("\x1b[{code};{modifier}~")
    }
}

fn function_sequence(number: u8, modifier: u8) -> Option<String> {
    let final_byte = match number {
        1 => Some('P'),
        2 => Some('Q'),
        3 => Some('R'),
        4 => Some('S'),
        _ => None,
    };
    if let Some(final_byte) = final_byte {
        return Some(if modifier == 1 {
            format!("\x1bO{final_byte}")
        } else {
            format!("\x1b[1;{modifier}{final_byte}")
        });
    }
    let code = match number {
        5 => 15,
        6 => 17,
        7 => 18,
        8 => 19,
        9 => 20,
        10 => 21,
        11 => 23,
        12 => 24,
        _ => return None,
    };
    Some(tilde_sequence(code, modifier))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Claude Code opens the alternate screen on its first byte and never
    /// leaves it, so a render that steps off to reach the history underneath
    /// hands back the empty grid the agent never drew on.
    #[test]
    fn history_renders_the_screen_an_agent_drew_on_the_alternate_screen() {
        let mut log = b"$ claude\r\n".to_vec();
        log.extend_from_slice(b"\x1b[?1049h\x1b[H");
        log.extend_from_slice(b"Do you want to create hello.txt?\r\n");
        log.extend_from_slice(b" 1. Yes\r\n 2. No");

        let (page, total, offset) = render_history_rows(&log[..], 40, 6, 0, 6).unwrap();
        let newest = String::from_utf8_lossy(&page).into_owned();
        assert!(
            newest.contains("Do you want to create hello.txt?"),
            "{newest}"
        );
        assert!(newest.contains("2. No"), "{newest}");
        assert_eq!(offset, 0);
        // The screen the agent drew, plus the shell line it opened over.
        assert_eq!(total, 7);

        // That line stays reachable above the agent's screen rather than being
        // buried under the screenful of blanks the alternate screen replaced.
        let (page, _, offset) = render_history_rows(&log[..], 40, 6, 1, 6).unwrap();
        let older = String::from_utf8_lossy(&page).into_owned();
        assert_eq!(offset, 1);
        assert!(older.contains("$ claude"), "{older}");
    }

    /// A page of blank rows still carries a reset per row, so a caller cannot
    /// ask whether the replay drew anything by asking whether the page is
    /// empty. Reading a session whose window reconstructed nothing turns on
    /// telling those two apart.
    #[test]
    fn a_page_of_blank_rows_reads_as_nothing_drawn() {
        let blank = render_history_rows(&b"\r\n\r\n\r\n"[..], 40, 6, 0, 6)
            .unwrap()
            .0;
        assert!(!blank.is_empty(), "the rows are there: {blank:?}");
        assert!(!page_has_content(&blank), "but nothing is on them");

        let drawn = render_history_rows(&b"\r\n\r\nhello\r\n"[..], 40, 6, 0, 6)
            .unwrap()
            .0;
        assert!(page_has_content(&drawn));

        // Colour is not content: an agent painting a blank row in its own
        // background leaves a sequence behind and no cell anybody can read.
        assert!(!page_has_content(b"\x1b[38;2;153;153;153m\x1b[m\n\x1b[m"));
        // Nor is a sequence the page was cut off in the middle of.
        assert!(!page_has_content(b"\x1b[38;2;153"));
        assert!(page_has_content(b"\x1b[mx"));
    }

    /// An agent that closes the alternate screen leaves the shell's own
    /// scrollback showing, which is what has to come back then.
    #[test]
    fn history_renders_what_is_left_after_an_agent_closes_the_alternate_screen() {
        let mut log = b"$ claude\r\n".to_vec();
        log.extend_from_slice(b"\x1b[?1049h\x1b[Hagent screen\x1b[?1049l");
        log.extend_from_slice(b"$ echo done\r\ndone\r\n");

        let (page, _, _) = render_history_rows(&log[..], 40, 6, 0, 6).unwrap();
        let text = String::from_utf8_lossy(&page).into_owned();
        assert!(text.contains("$ echo done"), "{text}");
        assert!(text.contains("done"), "{text}");
        assert!(!text.contains("agent screen"), "{text}");
    }

    #[test]
    fn a_wheel_event_is_reported_to_an_application_that_asked_for_the_mouse() {
        use vt100::{MouseProtocolEncoding, MouseProtocolMode};

        let wheel = |kind| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };

        // Buttons 64 and 65 in SGR, at the one-based cell the wheel is over.
        assert_eq!(
            mouse_report(
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Sgr,
                wheel(MouseEventKind::ScrollUp),
                4,
                9,
            ),
            Some(b"\x1b[<64;5;10M".to_vec())
        );
        assert_eq!(
            mouse_report(
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Sgr,
                wheel(MouseEventKind::ScrollDown),
                4,
                9,
            ),
            Some(b"\x1b[<65;5;10M".to_vec())
        );
        // The default encoding offsets every field by 32.
        assert_eq!(
            mouse_report(
                MouseProtocolMode::Press,
                MouseProtocolEncoding::Default,
                wheel(MouseEventKind::ScrollUp),
                0,
                0,
            ),
            Some(vec![0x1b, b'[', b'M', 96, 33, 33])
        );
        // An application that never asked for the mouse leaves the wheel to
        // Muxloom's own scrollback.
        assert_eq!(
            mouse_report(
                MouseProtocolMode::None,
                MouseProtocolEncoding::Sgr,
                wheel(MouseEventKind::ScrollUp),
                0,
                0,
            ),
            None
        );
    }

    #[test]
    fn scrollback_buffer_retains_lines_and_clamps_the_offset() {
        // Guards the emulator-scrollback behaviour the terminal scroll relies on.
        let mut parser = vt100::Parser::new(2, 10, SCROLLBACK_LINES);
        for index in 0..10 {
            parser.process(format!("line{index}\r\n").as_bytes());
        }
        assert_eq!(parser.screen().scrollback(), 0, "starts at the live bottom");
        parser.set_scrollback(3);
        assert_eq!(parser.screen().scrollback(), 3);
        parser.set_scrollback(usize::MAX);
        let deepest = parser.screen().scrollback();
        assert!(deepest >= 3, "output scrolled into scrollback: {deepest}");
        parser.set_scrollback(0);
        assert_eq!(
            parser.screen().scrollback(),
            0,
            "returns to the live bottom"
        );
    }

    /// Feeds `stream` twice: straight into one parser, and through the
    /// harvester into another in ragged chunks so the scanner has to survive
    /// splits mid-sequence. Returns (raw, harvested).
    fn feed_both(rows: u16, columns: u16, stream: &str) -> (vt100::Parser, vt100::Parser) {
        let mut raw = vt100::Parser::new(rows, columns, SCROLLBACK_LINES);
        raw.process(stream.as_bytes());
        let mut kept = vt100::Parser::new(rows, columns, SCROLLBACK_LINES);
        let mut inline = InlineScrollback::default();
        for chunk in stream.as_bytes().chunks(7) {
            inline.process(&mut kept, chunk);
        }
        (raw, kept)
    }

    fn deepest_scrollback(parser: &mut vt100::Parser) -> usize {
        parser.set_scrollback(usize::MAX);
        let deepest = parser.screen().scrollback();
        parser.set_scrollback(0);
        deepest
    }

    #[test]
    fn scrolling_inside_a_pinned_footer_region_fills_the_scrollback() {
        // The shape Codex prints its transcript with: a region anchored to the
        // first row, the cursor parked on that region's last row, one newline
        // per finished line, and a composer painted below the region.
        let mut stream = String::from("\x1b[5;1Hprompt>\x1b[6;1Hstatus");
        for line in 1..=8 {
            stream.push_str(&format!(
                "\x1b[1;4r\x1b[4;1H\r\n\x1b[Kline{line}\x1b[r\x1b[5;8H"
            ));
        }
        let (mut raw, mut kept) = feed_both(6, 20, &stream);

        assert_eq!(
            kept.screen().contents(),
            raw.screen().contents(),
            "the visible screen must match what the agent painted"
        );
        assert_eq!(
            kept.screen().contents_formatted(),
            raw.screen().contents_formatted(),
            "styling must survive the rewrite"
        );
        assert!(
            kept.screen().contents().ends_with("prompt>\nstatus"),
            "the pinned footer must stay below the region: {:?}",
            kept.screen().contents()
        );
        assert_eq!(
            deepest_scrollback(&mut raw),
            0,
            "vt100 alone keeps nothing from a region scroll"
        );
        assert_eq!(deepest_scrollback(&mut kept), 8);

        kept.set_scrollback(4);
        assert_eq!(
            kept.screen().contents(),
            "line1\nline2\nline3\nline4\nline5\nline6",
            "paging up must reveal the finished lines"
        );
    }

    #[test]
    fn regions_that_do_not_start_at_the_top_are_left_to_vt100() {
        // Only a region anchored to the first row pushes its top line out of
        // the screen; anything else scrolls in place and keeps no history.
        let (raw, mut kept) = feed_both(6, 20, "\x1b[2;4r\x1b[4;1H\r\nmiddle");

        assert_eq!(kept.screen().contents(), raw.screen().contents());
        assert_eq!(deepest_scrollback(&mut kept), 0);
    }

    #[test]
    fn newlines_the_agent_writes_elsewhere_are_untouched() {
        // A newline above the region's last row only moves the cursor, and a
        // newline inside an OSC payload is not a newline at all.
        let (raw, mut kept) = feed_both(6, 20, "\x1b[1;4r\x1b]0;ti\ntle\x07\x1b[2;1H\nplain");

        assert_eq!(kept.screen().contents(), raw.screen().contents());
        assert_eq!(deepest_scrollback(&mut kept), 0);
    }

    /// The stream a Codex-shaped agent writes for `lines`: a region anchored
    /// to the top, one newline per finished line, and a footer below it.
    fn transcript(lines: std::ops::RangeInclusive<u32>) -> String {
        let mut stream = String::from("\x1b[5;1Hprompt>\x1b[6;1Hstatus");
        for line in lines {
            stream.push_str(&format!(
                "\x1b[1;4r\x1b[4;1H\r\n\x1b[Kline{line}\x1b[r\x1b[5;8H"
            ));
        }
        stream
    }

    /// A screen tall enough that these tests can read every row they seed:
    /// vt100 0.15 computes a screenful past the scrollback offset, which
    /// underflows once the offset passes the screen height. Release builds
    /// wrap and still render the right rows, but a test build aborts.
    const SEED_ROWS: u16 = 40;
    const SEED_COLUMNS: u16 = 20;

    /// Replays `stream` into a client the way an attach does — rendered
    /// history up to `split`, then the raw output the daemon still holds —
    /// and returns it beside a parser that watched the whole session go by.
    fn seed_and_continue(
        stream: &str,
        split: usize,
        keep: usize,
    ) -> (vt100::Parser, vt100::Parser) {
        let (seeded, rest) = stream.as_bytes().split_at(split);
        let seed = render_scrollback_seed(seeded, SEED_COLUMNS, SEED_ROWS, keep).expect("seed");
        let mut client = vt100::Parser::new(SEED_ROWS, SEED_COLUMNS, SCROLLBACK_LINES);
        let mut inline = InlineScrollback::default();
        inline.process(&mut client, &seed);
        for chunk in rest.chunks(7) {
            inline.process(&mut client, chunk);
        }
        (client, feed_both(SEED_ROWS, SEED_COLUMNS, stream).1)
    }

    fn assert_same_history(client: &mut vt100::Parser, whole: &mut vt100::Parser) {
        assert_eq!(
            client.screen().contents(),
            whole.screen().contents(),
            "the screen a client lands on"
        );
        let depth = deepest_scrollback(whole);
        assert_eq!(deepest_scrollback(client), depth, "rows to page through");
        for offset in 1..=depth {
            client.set_scrollback(offset);
            whole.set_scrollback(offset);
            assert_eq!(
                client.screen().contents(),
                whole.screen().contents(),
                "scrolled back {offset} rows"
            );
        }
        client.set_scrollback(0);
        whole.set_scrollback(0);
    }

    #[test]
    fn a_seed_hands_a_client_history_the_raw_output_never_held() {
        // The whole session is rendered into the seed, so the client can page
        // back through it without replaying a byte of the original stream.
        let stream = transcript(1..=30);
        let (mut client, mut whole) = seed_and_continue(&stream, stream.len(), 100);

        assert_eq!(deepest_scrollback(&mut whole), 30);
        assert_same_history(&mut client, &mut whole);
    }

    #[test]
    fn a_seed_leaves_no_seam_where_the_replayed_output_takes_over() {
        // What an attach actually does: rendered history up to the point the
        // daemon still has raw output for, then that output. The agent only
        // repaints what changed, so the seam shows up as blank rows if the
        // seed stops short of handing over the screen it left off on.
        let stream = transcript(1..=30);
        // Split where the agent finished a line, the way a session's log is
        // whole up to the point the daemon's retained output picks it up.
        let split = transcript(1..=15).len();
        let (mut client, mut whole) = seed_and_continue(&stream, split, 100);

        assert_same_history(&mut client, &mut whole);
    }

    #[test]
    fn a_seed_keeps_a_line_that_ran_off_the_right_edge_whole() {
        // An overlong line is two rows that read as one. The client has to
        // learn that from the seed, since nothing else says they are joined.
        let mut stream = String::new();
        for line in 1..=30 {
            stream.push_str(&format!("line{line:02} {}\r\n", "x".repeat(28)));
        }
        let (mut client, mut whole) = seed_and_continue(&stream, stream.len(), 100);

        let depth = deepest_scrollback(&mut whole);
        assert!(
            (1..=depth).any(|offset| {
                whole.set_scrollback(offset);
                whole
                    .screen()
                    .contents()
                    .lines()
                    .next()
                    .unwrap()
                    .chars()
                    .count()
                    > usize::from(SEED_COLUMNS)
            }),
            "the fixture must produce a wrapped row"
        );
        whole.set_scrollback(0);
        assert_same_history(&mut client, &mut whole);
    }

    #[test]
    fn a_seed_keeps_only_the_rows_it_was_asked_for() {
        let stream = transcript(1..=30);
        let seed =
            render_scrollback_seed(stream.as_bytes(), SEED_COLUMNS, SEED_ROWS, 10).expect("seed");
        let mut client = vt100::Parser::new(SEED_ROWS, SEED_COLUMNS, SCROLLBACK_LINES);
        InlineScrollback::default().process(&mut client, &seed);

        assert_eq!(deepest_scrollback(&mut client), 10);
        client.set_scrollback(10);
        assert!(
            client.screen().contents().starts_with("line17"),
            "the newest rows are the ones worth keeping: {:?}",
            client.screen().contents()
        );
    }

    #[test]
    fn nothing_to_seed_costs_nothing() {
        assert!(
            render_scrollback_seed(b"".as_slice(), SEED_COLUMNS, SEED_ROWS, 100)
                .expect("seed")
                .is_empty(),
            "a session with no output"
        );
        assert!(
            render_scrollback_seed(transcript(1..=30).as_bytes(), SEED_COLUMNS, SEED_ROWS, 0)
                .expect("seed")
                .is_empty(),
            "a client that asked for no history"
        );
        assert!(
            render_scrollback_seed(b"hello".as_slice(), SEED_COLUMNS, SEED_ROWS, 100)
                .expect("seed")
                .is_empty(),
            "a session still on its first screen, which the replay repaints"
        );
    }

    #[test]
    fn a_seed_leaves_an_alternate_screen_to_the_replay() {
        // Restoring a full-screen app's display onto the primary screen would
        // paste it into the history, so the seed stops at the rows below it.
        let stream = format!("{}\x1b[?1049hfull screen", transcript(1..=30));
        let seed =
            render_scrollback_seed(stream.as_bytes(), SEED_COLUMNS, SEED_ROWS, 100).expect("seed");
        let mut client = vt100::Parser::new(SEED_ROWS, SEED_COLUMNS, SCROLLBACK_LINES);
        InlineScrollback::default().process(&mut client, &seed);

        assert!(!client.screen().alternate_screen());
        assert!(!client.screen().contents().contains("full screen"));
        assert_eq!(deepest_scrollback(&mut client), 30);
    }

    /// The text of a rendered history page, with the attributes taken back off.
    fn page_text(page: &[u8]) -> String {
        let text = String::from_utf8(page.to_vec()).expect("utf-8 page");
        let mut plain = String::with_capacity(text.len());
        let mut characters = text.chars();
        while let Some(character) = characters.next() {
            if character != '\x1b' {
                plain.push(character);
                continue;
            }
            // Step over the sequence's introducer before looking for the final
            // byte, which shares its range.
            characters.next();
            for escape in characters.by_ref() {
                if ('@'..='~').contains(&escape) {
                    break;
                }
            }
        }
        plain
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_string()
    }

    #[test]
    fn a_history_page_reads_back_the_rows_an_emulator_would_scroll_to() {
        // What makes a page a continuation of an attached emulator rather than
        // a jump: at the same offset it holds the same rows, because both count
        // rows a terminal showed instead of lines an agent wrote.
        let stream = transcript(1..=30);
        let mut whole = feed_both(SEED_ROWS, SEED_COLUMNS, &stream).1;
        let depth = deepest_scrollback(&mut whole);
        assert_eq!(depth, 30);

        for offset in [0, 7, depth] {
            let (page, total, actual) = render_history_rows(
                stream.as_bytes(),
                SEED_COLUMNS,
                SEED_ROWS,
                offset,
                usize::from(SEED_ROWS),
            )
            .expect("page");

            assert_eq!(actual, offset, "the offset the page was read at");
            assert_eq!(total, depth + usize::from(SEED_ROWS), "rows in all");
            whole.set_scrollback(offset);
            assert_eq!(
                page_text(&page),
                whole.screen().contents().trim_end(),
                "the screen {offset} rows up"
            );
        }
        whole.set_scrollback(0);
    }

    #[test]
    fn a_page_counted_from_the_drawing_holds_what_a_program_drew_at_the_top() {
        // Codex on a tall pane: clear, paint a welcome box on the first rows,
        // leave the rest of the grid blank. Counted from the grid's bottom the
        // newest three rows are three blanks; counted from the drawing they
        // are the last three rows the program drew.
        let stream =
            "\x1b[2J\x1b[H\x1b[1;1Hone\x1b[2;1Htwo\x1b[3;1Hthree\x1b[4;1Hfour\x1b[5;1Hfive";
        let grid = render_history_page(stream.as_bytes(), 40, 20, 0, 3, Anchor::Grid).unwrap();
        assert!(!page_has_content(&grid.page), "{:?}", page_text(&grid.page));
        assert_eq!(grid.total, 20);
        let drawn = render_history_page(stream.as_bytes(), 40, 20, 0, 3, Anchor::Drawn).unwrap();
        assert_eq!(page_text(&drawn.page), "three\nfour\nfive");
        assert_eq!(
            drawn.total, 5,
            "the blank rows under the drawing are not history"
        );
        assert!(!drawn.alternate_screen);
        // Paging up from there reaches the rows above, and stops at the top.
        let above = render_history_page(stream.as_bytes(), 40, 20, 3, 3, Anchor::Drawn).unwrap();
        assert_eq!(page_text(&above.page), "one\ntwo");
        assert_eq!(above.offset_from_bottom, 3);
        let past = render_history_page(stream.as_bytes(), 40, 20, 50, 3, Anchor::Drawn).unwrap();
        assert_eq!(page_text(&past.page), "one");
        assert_eq!(
            past.offset_from_bottom, 4,
            "the offset is clamped to what there is"
        );
        // A grid whose drawing fills it is counted the same either way.
        let full = transcript(1..=30);
        let from_grid = render_history_page(full.as_bytes(), 20, 6, 4, 6, Anchor::Grid).unwrap();
        let from_drawn = render_history_page(full.as_bytes(), 20, 6, 4, 6, Anchor::Drawn).unwrap();
        assert_eq!(page_text(&from_grid.page), page_text(&from_drawn.page));
    }

    #[test]
    fn a_row_that_ran_off_the_edge_is_marked_for_the_reader() {
        // A line wider than the pane wraps onto the row below; the page marks
        // the row it broke at so a reader can join the two back together, and
        // leaves a row that merely reached the edge alone.
        let stream = "0123456789abcdefghijKLMNO\r\nshort\r\n01234567890123456789\r\nend\r\n";
        let page = render_history_page(stream.as_bytes(), 20, 8, 0, 8, Anchor::Drawn)
            .unwrap()
            .page;
        let mark = String::from_utf8(WRAPPED_ROW_MARK.to_vec()).unwrap();
        let text = String::from_utf8(page).unwrap();
        let rows: Vec<&str> = text.split('\n').collect();
        assert_eq!(rows.len(), 5, "{text:?}");
        assert!(
            rows[0].ends_with(&mark),
            "the broken row is marked: {:?}",
            rows[0]
        );
        assert!(
            !rows[1].ends_with(&mark),
            "its continuation is not: {:?}",
            rows[1]
        );
        assert!(
            !rows[3].ends_with(&mark),
            "a row at the edge is not: {:?}",
            rows[3]
        );
        assert_eq!(
            page_text(text.replace(&mark, "").as_bytes()),
            "0123456789abcdefghij\nKLMNO\nshort\n01234567890123456789\nend"
        );
        // The mark is an escape, not content: a page of marked blanks is blank.
        let mut blank = b"\x1b[m".to_vec();
        blank.extend_from_slice(WRAPPED_ROW_MARK);
        assert!(!page_has_content(&blank));
    }

    /// Claude Code does not let the terminal wrap its text. It positions every
    /// word with an absolute column - `ESC [ <n> G` - computed for the width
    /// the pane had when it wrote them, which is what its capture is full of.
    /// Replayed narrower than that, every column past the edge is clamped onto
    /// the last cell, so the words there overwrite each other and the line is
    /// destroyed rather than reflowed.
    #[test]
    fn absolutely_positioned_history_needs_the_width_it_was_written_at() {
        let words = [
            "the",
            "dashboard",
            "and",
            "a",
            "person",
            "all",
            "from",
            "a",
            "chat",
            "app",
            "still",
            "minted",
            "one",
            "so",
            "the",
            "board",
            "was",
            "a",
            "place",
            "where",
        ];
        let mut stream = String::new();
        let mut column = 1;
        for word in words {
            stream.push_str(&format!("\x1b[{column}G{word}"));
            column += word.len() + 1;
        }
        stream.push_str("\r\x1b[1B");
        let reached = column;
        assert!(
            (81..=120).contains(&reached),
            "the line has to reach past 80 to make the point: {reached}"
        );

        let words_at = |columns: u16| -> Vec<&'static str> {
            let text = page_text(
                &render_history_page(stream.as_bytes(), columns, 8, 0, 8, Anchor::Drawn)
                    .unwrap()
                    .page,
            );
            words
                .into_iter()
                .filter(|word| text.contains(word))
                .collect()
        };
        // At the width it was written at, every word is where it was put.
        assert_eq!(words_at(120).len(), words.len());
        // Narrower, the tail of the line is gone: not wrapped onto the next
        // row, not truncated at a word boundary - overwritten in place.
        let narrow = words_at(80);
        assert!(
            !narrow.contains(&"where"),
            "the last word should have been clamped away: {narrow:?}"
        );
        assert!(
            narrow.len() < words.len(),
            "a narrower replay loses the tail: {narrow:?}"
        );
    }

    #[test]
    fn the_width_a_window_needs_is_read_off_what_placed_its_text() {
        // Text put at an absolute column needs the grid to reach where that
        // text ends, not where it starts.
        let placed = "\x1b[40Ganything";
        assert_eq!(widest_column(placed.as_bytes()).unwrap(), 47);
        // Row-then-column too, and the widest of several wins whatever order
        // they came in.
        let jumped = "\x1b[3;90Hx\x1b[2;10Hyyyy";
        assert_eq!(widest_column(jumped.as_bytes()).unwrap(), 90);

        // A line ends what was placed on it, so the next line starts over.
        let two = "\x1b[70Gabc\r\ndefghij";
        assert_eq!(widest_column(two.as_bytes()).unwrap(), 72);

        // A program that lets the terminal wrap for it says nothing about its
        // width, and the length of what it printed is not an answer: counting
        // that would replay ordinary shell output on a grid wide enough to
        // stop it wrapping, moving every line that was already correct.
        let soft = "x".repeat(400);
        assert_eq!(widest_column(soft.as_bytes()).unwrap(), 0);
        // Colour in the middle of placed text does not end it, and a
        // multi-byte character is one column rather than its bytes.
        let coloured = "\x1b[30G\x1b[1max\x1b[m\u{4f60}\u{597d}";
        assert_eq!(widest_column(coloured.as_bytes()).unwrap(), 33);
        // And a column out of a log that anything may have written is bounded.
        let absurd = "\x1b[99999Gx";
        assert_eq!(
            widest_column(absurd.as_bytes()).unwrap(),
            REPLAY_COLUMNS_LIMIT
        );
    }

    #[test]
    fn a_history_page_stops_at_the_oldest_row_the_window_reaches() {
        // The daemon hands over a window of the log, and rows older than it
        // simply are not in there. Saying so is what lets the caller widen the
        // window instead of believing the history ended.
        let stream = transcript(1..=30);
        let (page, total, actual) = render_history_rows(
            stream.as_bytes(),
            SEED_COLUMNS,
            SEED_ROWS,
            500,
            usize::from(SEED_ROWS),
        )
        .expect("page");

        assert_eq!(actual, 30, "as far back as the rows go");
        assert_eq!(total, 30 + usize::from(SEED_ROWS));
        assert!(
            page_text(&page).trim_start().starts_with("line1\n"),
            "the oldest rows: {:?}",
            page_text(&page)
        );
    }

    #[test]
    fn shrinking_after_a_wide_glyph_at_the_boundary_stays_valid() {
        let mut parser = vt100::Parser::new(3, 141, 0);
        parser.process(b"\x1b[?1000h\x1b[?2004h\x1b[?1049h");
        parser.process(b"\x1b[1;139H");
        parser.process("界".as_bytes());

        resize_parser(&mut parser, 3, 139);
        parser.process(b"\x1b[1;139H\x1b[K");

        assert_eq!(parser.screen().size(), (3, 139));
        assert!(parser.screen().alternate_screen());
        assert!(parser.screen().bracketed_paste());
        assert_ne!(
            parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::None
        );
    }

    #[test]
    fn a_pane_shorter_than_its_grid_follows_the_cursor_down_and_no_further() {
        let mut parser = vt100::Parser::new(5, 20, 100);
        assert_eq!(
            view_top(parser.screen(), 3),
            0,
            "a fresh shell, prompt on top"
        );
        parser.process(b"one\r\ntwo\r\nthree");
        assert_eq!(
            view_top(parser.screen(), 3),
            0,
            "the cursor is on the third row"
        );
        parser.process(b"\r\nfour");
        assert_eq!(view_top(parser.screen(), 3), 1, "and now on the fourth");
        parser.process(b"\r\nfive\r\nsix\r\nseven");
        assert_eq!(view_top(parser.screen(), 3), 2, "never past the last row");
        assert_eq!(
            view_top(parser.screen(), 5),
            0,
            "a pane that fits shows it all"
        );
        // Scrolled back, the live rows have moved down the view, so a pane
        // following the cursor shows the bottom of what the view holds.
        parser.set_scrollback(1);
        assert_eq!(view_top(parser.screen(), 3), 2);
    }

    #[test]
    fn a_narrower_pane_keeps_what_was_written_in_its_new_last_column() {
        let mut parser = vt100::Parser::new(3, 30, 0);
        parser.process(b"the quick brown fox\r\n");
        parser.process("界".repeat(10).as_bytes());
        // An agent mid-frame, with a background colour still active.
        parser.process(b"\r\n\x1b[44m");

        resize_parser(&mut parser, 3, 19);

        let screen = parser.screen();
        assert_eq!(
            screen.contents_between(0, 0, 0, 19),
            "the quick brown fox",
            "a narrow character that still fits is not erased to make room for a wide one"
        );
        assert!(
            screen.cell(1, 18).is_some_and(|cell| !cell.is_wide()),
            "a wide glyph cut in half by the new edge is still cleared"
        );
        assert_eq!(screen.contents_between(1, 0, 1, 18), "界".repeat(9));
        for row in 0..3 {
            assert_eq!(
                screen.cell(row, 18).map(|cell| cell.bgcolor()),
                Some(vt100::Color::Default),
                "clearing the edge leaves no trace of the colour the agent was drawing in"
            );
        }
        // And what the agent goes on to draw is in the colour it chose.
        parser.process(b"x");
        assert_eq!(
            parser.screen().cell(2, 0).map(|cell| cell.bgcolor()),
            Some(vt100::Color::Idx(4))
        );
    }

    #[test]
    fn the_repaint_nudge_leaves_the_last_column_as_it_was() {
        // A reattach asks the agent for a full frame by widening the grid a
        // column and narrowing it back. The agent may redraw only what moved,
        // so the column the nudge passes over has to come back intact.
        let mut parser = vt100::Parser::new(2, 20, 0);
        parser.process(b"0123456789abcdefghij\x1b[2;1H| box edge, right  |");
        let before = parser.screen().contents();

        resize_parser(&mut parser, 2, 21);
        resize_parser(&mut parser, 2, 20);

        assert_eq!(parser.screen().contents(), before);
    }

    /// A shell has printed ten lines and sits at its prompt on the eleventh
    /// row of a 24-row pane. The pane gets shorter: the layout changed, a
    /// window was resized, a phone attached.
    fn shell_at_its_prompt() -> vt100::Parser {
        let mut parser = vt100::Parser::new(24, 40, 1_000);
        for line in 0..10 {
            parser.process(format!("line{line}\r\n").as_bytes());
        }
        parser.process(b"$ ls");
        parser
    }

    #[test]
    fn a_shorter_pane_leaves_a_screen_that_still_fits_where_it_was() {
        let mut parser = shell_at_its_prompt();
        let before = parser.screen().contents();

        resize_parser(&mut parser, 12, 40);

        assert_eq!(
            parser.screen().contents(),
            before,
            "everything drawn still fits in twelve rows, so nothing may move, let alone vanish"
        );
        assert_eq!(
            parser.screen().cursor_position(),
            (10, 4),
            "the cursor stays where the shell left it; at the top of the screen, the next \
             thing the shell writes would land over somebody else's line"
        );
    }

    #[test]
    fn a_shorter_pane_scrolls_what_no_longer_fits_into_history() {
        let mut parser = shell_at_its_prompt();

        resize_parser(&mut parser, 6, 40);
        parser.process(b" -l");

        assert_eq!(
            parser.screen().contents(),
            "line5\nline6\nline7\nline8\nline9\n$ ls -l",
            "the prompt keeps the bottom row, and what the shell writes next follows it"
        );
        assert_eq!(parser.screen().cursor_position(), (5, 7));
        parser.set_scrollback(usize::MAX);
        assert_eq!(
            parser.screen().scrollback(),
            5,
            "the rows that left the top are history a person can scroll back to, not gone"
        );
        assert!(parser.screen().contents().starts_with("line0\n"));
    }

    #[test]
    fn a_shorter_pane_keeps_what_was_drawn_below_the_cursor() {
        // Claude Code never takes the alternate screen: its composer and the
        // hints under it are drawn inline at the bottom of the grid, with the
        // cursor parked inside the composer above them.
        let mut parser = vt100::Parser::new(24, 40, 1_000);
        for row in 1..=24 {
            parser.process(format!("\x1b[{row};1Hrow{row}").as_bytes());
        }
        parser.process(b"\x1b[21;3H");

        resize_parser(&mut parser, 20, 40);

        let contents = parser.screen().contents();
        assert!(
            contents.starts_with("row5\n") && contents.ends_with("\nrow24"),
            "the bottom of the drawing survives a shrink, and the top goes: {contents:?}"
        );
        assert_eq!(
            parser.screen().cursor_position(),
            (16, 2),
            "and the cursor moves up with the line it was on"
        );
    }

    #[test]
    fn one_drain_takes_a_burst_in_pieces_rather_than_all_of_it() {
        let (mut session, feed) = TerminalSession::queued(80, 24);
        // Four drains' worth, in pieces the size a session's output arrives
        // in, and a word at the end that says the whole burst has been read.
        let piece = vec![b'x'; 16 * 1024];
        for _ in 0..(4 * DRAIN_BUDGET / piece.len()) {
            feed.send(TerminalEvent::Output(piece.clone())).unwrap();
        }
        feed.send(TerminalEvent::Output(b"\r\nEND".to_vec()))
            .unwrap();

        assert!(session.drain(), "the first drain reads what is waiting");
        assert!(
            !session.screen().contents().contains("END"),
            "one drain must not swallow a whole burst: it runs the bytes through the emulator on \
             the thread that draws, so the window answers nothing until it returns"
        );

        // What did not fit is left for the next drain, not dropped.
        let mut drains = 1;
        while !session.screen().contents().contains("END") {
            assert!(
                drains < 100,
                "the rest of the burst has to arrive on later drains; stopped seeing any after \
                 {drains}"
            );
            session.drain();
            drains += 1;
        }
    }

    #[test]
    fn scrolling_up_does_not_change_what_the_agent_is_doing_now() {
        let mut session = TerminalSession::detached(20, 4);
        for line in 1..=12 {
            session.parser.process(format!("line{line}\r\n").as_bytes());
        }
        session.set_scrollback(3);

        assert!(
            session.screen().contents().contains("line9"),
            "the user is looking at rows that scrolled off"
        );
        let live = session.live_contents();
        assert!(
            live.contains("line12") && !live.contains("line9"),
            "the live screen is the bottom of the session, not the view: {live:?}"
        );
        assert_eq!(
            session.scrollback(),
            3,
            "reading it leaves the user where they were"
        );
    }

    #[test]
    fn encodes_control_and_modified_navigation() {
        assert_eq!(
            encode_key(
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
                false
            ),
            Some(vec![4])
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL), false),
            Some(b"\x1b[1;5A".to_vec())
        );
    }

    #[test]
    fn alt_reaches_keys_that_have_no_modified_form_of_their_own() {
        let alt = |code| encode_key(KeyEvent::new(code, KeyModifiers::ALT), false);
        assert_eq!(
            alt(KeyCode::Backspace),
            Some(b"\x1b\x7f".to_vec()),
            "Alt+Backspace deletes the word before the cursor, not one character"
        );
        assert_eq!(alt(KeyCode::Esc), Some(b"\x1b\x1b".to_vec()));
        assert_eq!(alt(KeyCode::Tab), Some(b"\x1b\t".to_vec()));
        assert_eq!(
            encode_key(
                KeyEvent::new(
                    KeyCode::Char('b'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT
                ),
                false
            ),
            Some(b"\x1b\x02".to_vec()),
            "Ctrl+Alt keeps both halves"
        );
        // Unmodified, every one of them is what it always was.
        let plain = |code| encode_key(KeyEvent::new(code, KeyModifiers::NONE), false);
        assert_eq!(plain(KeyCode::Backspace), Some(b"\x7f".to_vec()));
        assert_eq!(plain(KeyCode::Esc), Some(b"\x1b".to_vec()));
        assert_eq!(plain(KeyCode::Tab), Some(b"\t".to_vec()));
    }

    #[test]
    fn a_character_typed_with_altgr_is_that_character() {
        // Windows reports AltGr as Ctrl and Alt held together.
        let altgr = |character| {
            encode_key(
                KeyEvent::new(
                    KeyCode::Char(character),
                    KeyModifiers::CONTROL | KeyModifiers::ALT,
                ),
                false,
            )
        };
        assert_eq!(altgr('@'), Some(b"@".to_vec()), "not a NUL");
        assert_eq!(altgr('['), Some(b"[".to_vec()), "not an Escape");
        assert_eq!(altgr('{'), Some(b"{".to_vec()), "not dropped");
        assert_eq!(altgr('€'), Some("€".as_bytes().to_vec()));
        assert_eq!(altgr('ł'), Some("ł".as_bytes().to_vec()));
    }

    #[test]
    fn ctrl_backslash_bracket_caret_and_underscore_reach_the_session() {
        let control = |character| {
            encode_key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL),
                false,
            )
        };
        // What crossterm makes of the bytes a terminal sends for Ctrl+\, Ctrl+],
        // Ctrl+^ and Ctrl+_: each was dropped on the floor.
        assert_eq!(control('4'), Some(vec![0x1c]), "Ctrl+\\ is SIGQUIT");
        assert_eq!(control('5'), Some(vec![0x1d]));
        assert_eq!(control('6'), Some(vec![0x1e]));
        assert_eq!(control('7'), Some(vec![0x1f]), "Ctrl+_ is undo");
        assert_eq!(control('/'), Some(vec![0x1f]), "and so is Ctrl+/");
        assert_eq!(control('2'), Some(vec![0]));
        assert_eq!(control('8'), Some(vec![0x7f]));
    }

    #[test]
    fn modified_enter_inserts_a_newline() {
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), false),
            Some(b"\n".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), false),
            Some(b"\n".to_vec())
        );
        assert_eq!(
            encode_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false),
            Some(b"\r".to_vec())
        );
    }

    #[test]
    fn non_ascii_input_is_forwarded_as_utf8() {
        assert_eq!(
            encode_key(
                KeyEvent::new(KeyCode::Char('中'), KeyModifiers::NONE),
                false
            ),
            Some("中".as_bytes().to_vec())
        );
    }

    #[test]
    fn decset_1047_and_1048_enter_leave_alt_screen_and_save_cursor() {
        let mut parser = vt100::Parser::new(10, 40, 20);
        let mut inline = InlineScrollback::with_primary_snapshot();
        inline.process(&mut parser, b"primary line\x1b[3;5H");
        assert!(!parser.screen().alternate_screen());
        assert_eq!(parser.screen().cursor_position(), (2, 4));

        inline.process(&mut parser, b"\x1b[?1048;1047h\x1b[1;1HALT CONTENT");
        assert!(parser.screen().alternate_screen());
        assert!(parser.screen().contents().contains("ALT CONTENT"));
        assert!(inline.primary_snapshot().is_some());

        inline.process(&mut parser, b"\x1b[?1047;1048l");
        assert!(!parser.screen().alternate_screen());
        assert!(parser.screen().contents().contains("primary line"));
        assert_eq!(parser.screen().cursor_position(), (2, 4));
        assert!(inline.primary_snapshot().is_none());
    }

    #[test]
    fn inline_scrollback_isolates_primary_and_alt_scroll_regions() {
        let mut parser = vt100::Parser::new(10, 40, 20);
        let mut inline = InlineScrollback::default();
        inline.process(&mut parser, b"\x1b[1;7r");
        assert_eq!(inline.region_sequence().as_deref(), Some("\x1b[1;7r"));

        inline.process(&mut parser, b"\x1b[?1049h");
        assert_eq!(inline.region_sequence(), None);

        inline.process(&mut parser, b"\x1b[2;5r");
        assert_eq!(inline.region_sequence().as_deref(), Some("\x1b[2;5r"));

        inline.process(&mut parser, b"\x1b[?1049l");
        assert_eq!(inline.region_sequence().as_deref(), Some("\x1b[1;7r"));
    }

    #[test]
    fn synchronized_output_coalesces_split_frames_and_flushes_on_end() {
        let (mut session, feed) = TerminalSession::queued(40, 6);
        feed.send(TerminalEvent::Output(b"before\r\n".to_vec()))
            .unwrap();
        assert!(session.drain());
        assert!(session.screen().contents().contains("before"));

        feed.send(TerminalEvent::Output(
            b"\x1b[?2026h\x1b[2J\x1b[1;1Hhalf".to_vec(),
        ))
        .unwrap();
        assert!(!session.drain());
        assert!(session.screen().contents().contains("before"));
        assert!(!session.screen().contents().contains("half"));

        feed.send(TerminalEvent::Output(b"-done\x1b[?2026l".to_vec()))
            .unwrap();
        assert!(session.drain());
        assert!(session.screen().contents().contains("half-done"));
    }

    #[test]
    fn widest_column_ignores_osc_window_titles_and_ctrl_backspace_encodes_bs() {
        let stream = "\x1b[1Ghi\x1b]0;a very long window title that must not count\x07";
        assert_eq!(widest_column(stream.as_bytes()).unwrap(), 2);
        assert_eq!(
            encode_key(
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
                false
            ),
            Some(vec![0x08])
        );
    }

    #[test]
    fn cbt_cht_rep_and_hpb_vpb_keep_cursor_aligned_for_bubbletea_and_agy() {
        // Exact sequence shape `agy` (BubbleTea v2 / Ultraviolet) emits on its
        // status bar: `ctx 0% ` ending at col 98, bare LF, then `CSI 3 Z` (CBT
        // 3 tab stops back: 98 -> 96 -> 88 -> 80) before painting 20 chars.
        let mut parser = vt100::Parser::new(6, 100, SCROLLBACK_LINES);
        let mut inline = InlineScrollback::default();
        let stream = "\x1b[1;91H ctx 0% \n\x1b[3ZGemini 4 Neon · high";
        for chunk in stream.as_bytes().chunks(7) {
            inline.process(&mut parser, chunk);
        }
        let screen = parser.screen();
        assert_eq!(
            screen.cell(1, 80).unwrap().contents(),
            "G",
            "CBT 3 from col 98 must land on col 80 instead of wrapping onto row 2"
        );
        assert_eq!(
            screen.cell(2, 0).unwrap().contents(),
            "",
            "must not wrap onto row 2"
        );

        // CHT (CSI I), REP (CSI b), HPB (CSI j), VPB (CSI k).
        let mut p2 = vt100::Parser::new(4, 40, 0);
        let mut i2 = InlineScrollback::default();
        i2.process(
            &mut p2,
            b"\x1b[1;1HA\x1b[2IB\x1b[3b\x1b[2jC\x1b[2;5HD\x1b[1kE",
        );
        assert_eq!(p2.screen().cell(0, 0).unwrap().contents(), "A");
        assert_eq!(p2.screen().cell(0, 16).unwrap().contents(), "B");
        assert_eq!(p2.screen().cell(0, 17).unwrap().contents(), "B");
        assert_eq!(p2.screen().cell(0, 18).unwrap().contents(), "C");
        assert_eq!(p2.screen().cell(0, 19).unwrap().contents(), "B");
        assert_eq!(p2.screen().cell(1, 4).unwrap().contents(), "D");
        assert_eq!(p2.screen().cell(0, 5).unwrap().contents(), "E");
    }

    #[test]
    fn decawm_off_prevents_wrap_and_pending_wrap_drift() {
        let mut parser = vt100::Parser::new(3, 10, 0);
        let mut inline = InlineScrollback::default();
        // Write 9 chars, disable autowrap, write two chars at the right edge
        // (second overwrites col 9 without wrapping onto row 1), then re-enable.
        assert!(inline.auto_wrap());
        inline.process(&mut parser, b"123456789\x1b[?7lXY");
        assert!(!inline.auto_wrap());
        inline.process(&mut parser, b"\x1b[?7h\x1b[2DZ");
        assert!(inline.auto_wrap());
        let screen = parser.screen();
        assert_eq!(screen.cell(0, 9).unwrap().contents(), "Y");
        assert_eq!(
            screen.cell(0, 7).unwrap().contents(),
            "Z",
            "CUB 2 from right margin with DECAWM off must land on col 7, not col 8"
        );
        assert_eq!(screen.cell(1, 0).unwrap().contents(), "");
    }

    #[test]
    fn colon_sgr_subparameters_and_scroll_region_guards_preserve_rendering() {
        let mut parser = vt100::Parser::new(5, 20, 0);
        let mut inline = InlineScrollback::default();
        // ITU T.416 colon truecolor + curly underline + underline color.
        inline.process(
            &mut parser,
            b"\x1b[38:2::10:20:30;48:5:235;4:3;58:2::255:0:0mA\x1b[4:0mB",
        );
        let cell_a = parser.screen().cell(0, 0).unwrap();
        assert_eq!(cell_a.fgcolor(), vt100::Color::Rgb(10, 20, 30));
        assert_eq!(cell_a.bgcolor(), vt100::Color::Idx(235));
        assert!(cell_a.underline());
        let cell_b = parser.screen().cell(0, 1).unwrap();
        assert!(!cell_b.underline());

        // IL / DL outside scroll region must be no-ops and never shift outside rows.
        let mut p2 = vt100::Parser::new(5, 10, 0);
        let mut i2 = InlineScrollback::default();
        i2.process(
            &mut p2,
            b"\x1b[1;1Hr0\x1b[2;1Hr1\x1b[3;1Hr2\x1b[4;1Hr3\x1b[5;1Hr4\x1b[2;4r\x1b[5;1H\x1b[L\x1b[M",
        );
        assert_eq!(p2.screen().contents(), "r0\nr1\nr2\nr3\nr4");
    }

    #[test]
    fn vs16_emoji_keeps_cursor_aligned_and_split_bsu_coalesces_frames() {
        let mut parser = vt100::Parser::new(3, 30, 0);
        let mut inline = InlineScrollback::default();
        inline.process(&mut parser, "⚠️ok".as_bytes());
        // `⚠️` occupies col 0 with a blank continuation at col 1, so `ok` starts
        // at col 2 matching modern terminals and `agy`.
        assert_eq!(parser.screen().cell(0, 0).unwrap().contents(), "⚠️");
        assert_eq!(parser.screen().cell(0, 1).unwrap().contents(), " ");
        assert_eq!(parser.screen().cell(0, 2).unwrap().contents(), "o");
        assert_eq!(parser.screen().cell(0, 3).unwrap().contents(), "k");

        // Synchronized output marker split across two PTY reads.
        let (mut session, feed) = TerminalSession::queued(40, 6);
        feed.send(TerminalEvent::Output(b"before\x1b[?20".to_vec()))
            .unwrap();
        assert!(session.drain());
        assert!(session.screen().contents().contains("before"));

        feed.send(TerminalEvent::Output(b"26h\x1b[2J\x1b[1;1Hhalf".to_vec()))
            .unwrap();
        assert!(!session.drain());
        assert!(session.screen().contents().contains("before"));

        feed.send(TerminalEvent::Output(b"-done\x1b[?2026l".to_vec()))
            .unwrap();
        assert!(session.drain());
        assert!(session.screen().contents().contains("half-done"));
    }

    #[test]
    fn snapshot_round_trip_preserves_vs16_emoji_dim_strike_and_zwj_without_drift() {
        let mut daemon_parser = vt100::Parser::new(4, 30, 0);
        let mut daemon_inline = InlineScrollback::with_primary_snapshot();
        daemon_inline.process(
            &mut daemon_parser,
            "\x1b[2mdim\x1b[22;9mcut\x1b[29m ⚠️ok 🧑‍💻👍🏽end".as_bytes(),
        );
        let snap = format_screen_state(daemon_parser.screen(), &daemon_inline);

        let mut client_parser = vt100::Parser::new(4, 30, 0);
        let mut client_inline = InlineScrollback::default();
        client_inline.process(&mut client_parser, &snap);

        // No doubled space after `⚠️` across attach snapshot round-trip.
        assert_eq!(client_parser.screen().cell(0, 7).unwrap().contents(), "⚠️");
        assert_eq!(client_parser.screen().cell(0, 8).unwrap().contents(), " ");
        assert_eq!(client_parser.screen().cell(0, 9).unwrap().contents(), "o");
        assert_eq!(client_parser.screen().cell(0, 10).unwrap().contents(), "k");
        // ZWJ and skin-tone clusters stay aligned and survive snapshot round-trip.
        assert_eq!(client_inline.grapheme_override(0, 0, 12), Some("🧑‍💻"));
        assert_eq!(client_inline.grapheme_override(0, 0, 14), Some("👍🏽"));
        assert_eq!(client_parser.screen().cell(0, 16).unwrap().contents(), "e");
        assert_eq!(client_parser.screen().cell(0, 17).unwrap().contents(), "n");
        assert_eq!(client_parser.screen().cell(0, 18).unwrap().contents(), "d");
        // DIM and STRIKETHROUGH survive snapshot round-trip.
        assert_eq!(client_inline.extra_attrs(0, 0, 0), EXTRA_DIM);
        assert_eq!(client_inline.extra_attrs(0, 0, 3), EXTRA_STRIKE);
        assert_eq!(client_inline.extra_attrs(0, 0, 7), 0);
    }

    #[test]
    fn semicolon_underline_color_does_not_corrupt_sgr_and_decstbm_homes_to_origin() {
        let mut parser = vt100::Parser::new(5, 20, 0);
        let mut inline = InlineScrollback::default();
        // Semicolon `58;2;255;0;0` contains `0` (which vt100 would misread as
        // SGR reset) and `58;5;7` contains `7` (misread as inverse).
        inline.process(&mut parser, b"\x1b[1;31;58;2;255;0;0;58;5;7mA\x1b[59mB");
        let cell_a = parser.screen().cell(0, 0).unwrap();
        assert!(cell_a.bold());
        assert_eq!(cell_a.fgcolor(), vt100::Color::Idx(1));
        assert!(!cell_a.inverse());

        // DECSTBM with DECOM off must home the cursor to (0, 0), matching tmux/xterm.
        let mut p2 = vt100::Parser::new(5, 10, 0);
        let mut i2 = InlineScrollback::default();
        i2.process(&mut p2, b"\x1b[3;5rX");
        assert_eq!(p2.screen().cell(0, 0).unwrap().contents(), "X");
        assert_eq!(p2.screen().cell(2, 0).unwrap().contents(), "");
    }

    #[test]
    fn decstr_and_dec_special_graphics_line_drawing_render_cleanly() {
        let mut parser = vt100::Parser::new(4, 20, 0);
        let mut inline = InlineScrollback::default();
        inline.process(
            &mut parser,
            b"\x1b(0lqqk\x1b(B\r\n\x1b(0x\x1b(Bok\x1b(0x\x1b(B",
        );
        assert_eq!(parser.screen().contents(), "┌──┐\n│ok│");

        // DECSTR (`CSI ! p`) resets DECAWM, DIM/STRIKE, and scroll region.
        inline.process(&mut parser, b"\x1b[?7l\x1b[2;9m\x1b[2;4r\x1b[!pZ");
        assert!(inline.auto_wrap());
        assert_eq!(inline.cur_extra(), 0);
        assert_eq!(inline.region_sequence(), None);
        assert_eq!(inline.extra_attrs(0, 0, 0), 0);
    }

    #[test]
    fn in_band_muxloom_size_osc_synchronizes_parser_across_multi_viewer_resizes() {
        // Viewer A opens at 100x30 while connected to a daemon session.
        let mut parser = vt100::Parser::new(30, 100, SCROLLBACK_LINES);
        let mut inline = InlineScrollback::default();

        // Stream starts at 100x30 with a row at line 25 and long unwrapped text.
        let mut stream = Vec::new();
        stream.extend_from_slice(&muxloom_size_osc(100, 30));
        stream.extend_from_slice(b"\x1b[?1049h\x1b[2J");
        stream.extend_from_slice(b"\x1b[1;1HWIDE-HEADER-".as_slice());
        stream.extend_from_slice(&b"X".repeat(70));
        stream.extend_from_slice(b"\x1b[25;1HGHOST-ROW-25");
        inline.process(&mut parser, &stream);

        assert!(inline.daemon_tracks_pty_size());
        assert_eq!(parser.screen().size(), (30, 100));
        assert!(parser.screen().contents().contains("GHOST-ROW-25"));
        // At width 100, an 82-col line stayed on row 0 without wrapping onto row 1.
        assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "");

        // Now Viewer B (50x15) becomes active on the same PTY: in-band size OSC
        // arrives immediately before the child's 50x15 repaint in the SAME read!
        let mut mixed_chunk = Vec::new();
        mixed_chunk.extend_from_slice(&muxloom_size_osc(50, 15));
        mixed_chunk.extend_from_slice(b"\x1b[2J\x1b[1;1H");
        mixed_chunk.extend_from_slice(&b"A".repeat(55));
        mixed_chunk.extend_from_slice(b"\x1b[15;1HNARROW-FOOTER");
        inline.process(&mut parser, &mixed_chunk);

        assert_eq!(parser.screen().size(), (15, 50));
        // Wrapped cleanly at column 50 onto row 1 (`55 - 50 = 5` A's on row 1).
        assert_eq!(parser.screen().cell(1, 4).unwrap().contents(), "A");
        assert_eq!(parser.screen().cell(1, 5).unwrap().contents(), "");
        // No ghost row 25 survives, and row 14 holds the 50x15 footer.
        let rendered = parser.screen().contents();
        assert!(!rendered.contains("GHOST-ROW-25"), "{rendered:?}");
        assert!(rendered.contains("NARROW-FOOTER"), "{rendered:?}");

        // Viewer B disconnects -> daemon restores PTY to 100x30 in-band.
        let mut restore = muxloom_size_osc(100, 30);
        restore.extend_from_slice(b"\x1b[2J\x1b[30;1HRESTORED-FOOTER-30");
        inline.process(&mut parser, &restore);
        assert_eq!(parser.screen().size(), (30, 100));
        assert!(parser.screen().contents().contains("RESTORED-FOOTER-30"));
    }

    #[test]
    fn scan_terminal_modes_recovers_alt_screen_mouse_paste_and_primary_presence() {
        // Pure alt-screen TUI (`agy`-style startup preamble, zero primary text):
        let mut agy_stream =
            b"\x1b[?1049h\x1b[?25l\x1b[?2004h\x1b[?1004h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1h"
                .to_vec();
        agy_stream.extend_from_slice(&b"\x1b[1;1HAGY-FRAME".repeat(4096));
        let snap = scan_terminal_modes(&agy_stream[..]).unwrap();
        assert!(snap.alternate_screen);
        assert!(!snap.primary_had_output);
        assert!(snap.hide_cursor);
        assert!(snap.bracketed_paste);
        assert!(snap.focus_events);
        assert_eq!(snap.mouse_mode, Some(1003));
        assert_eq!(snap.mouse_encoding, Some(1006));
        assert!(snap.application_cursor);

        // Apply synthesized ANSI seed to a fresh parser + InlineScrollback:
        let mut parser = vt100::Parser::new(24, 80, 0);
        let mut inline = InlineScrollback::default();
        let seed = snap.to_ansi_seed();
        assert!(!seed.contains(&b'\n'), "mode seed must be newline-free");
        inline.process(&mut parser, &seed);
        assert!(parser.screen().alternate_screen());
        assert!(parser.screen().hide_cursor());
        assert!(parser.screen().bracketed_paste());
        assert!(parser.screen().application_cursor());
        assert_eq!(
            parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::AnyMotion
        );
        assert_eq!(
            parser.screen().mouse_protocol_encoding(),
            vt100::MouseProtocolEncoding::Sgr
        );
        assert!(inline.focus_events());
        assert!(
            inline.alternate_scroll(),
            "alternate scroll defaults to enabled"
        );

        // Primary output followed by alt-screen + explicit `?1007l`:
        let mixed = b"shell prompt$ ls\r\nfile.rs\r\n\x1b[?1049h\x1b[?1007lLESS";
        let mixed_snap = scan_terminal_modes(&mixed[..]).unwrap();
        assert!(mixed_snap.alternate_screen);
        assert!(mixed_snap.primary_had_output);
        assert_eq!(mixed_snap.alternate_scroll, Some(false));
    }
}
