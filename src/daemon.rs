use std::{fs, io::Read, path::Path, sync::OnceLock};

use crate::daemon_protocol::PROTOCOL_VERSION;

/// What this build stamps into the state directory while it is serving, so the
/// next client can tell whether it is talking to its own build.
///
/// The fourth field is what orders two of them. CI stamps in the number of
/// commits behind the build, which is the only thing that tells two nightlies
/// carrying the same package version apart; a build made by hand says `local`
/// and ranks above every numbered build of its version, because somebody made
/// it deliberately and means it to be in front.
///
/// Ordering is not identity, though, and only CI fills those fields in. Every
/// `cargo build` of one version stamped the same `local:local`, so a daemon
/// compiled from yesterday's source read as this build's own and went on
/// serving: the fix was in the binary, the running code was the old one, and
/// nothing short of stopping the daemon by hand changed that. So the file
/// itself ends the stamp — what it is called, and then the same size and write
/// time [`stash_executable`] has always used to tell one build's copy from
/// another's.
///
/// Outside the Unix-only module because the controller asks it too, to see
/// whether the daemon on a machine it is watching is behind this build. The
/// controller and the daemon are two files, so that comparison reads the rank
/// and never the whole stamp.
pub fn current_generation() -> String {
    format!(
        "{}:protocol-{}:{}:{}:{}",
        env!("CARGO_PKG_VERSION"),
        PROTOCOL_VERSION,
        option_env!("MUXLOOM_BUILD_ID").unwrap_or("local"),
        option_env!("MUXLOOM_BUILD_HEIGHT").unwrap_or("local"),
        running_executable_identity(),
    )
}

/// Which file this process is running, as the stamp spells it: what the
/// executable is called, then which copy of it.
///
/// The name is there so two stamps can tell whether they describe the same file
/// at all. Only copies of one file can be read as one being the other's
/// rebuild; a controller and the companion beside it are two files from one
/// commit, and reading those as rebuilds of each other is how a machine comes
/// to hand its daemon back and forth all day.
///
/// `unknown` when the executable cannot be read at all — a package manager that
/// replaced it mid-life is the ordinary reason. It names no file, so two builds
/// that both say `unknown` are not each other's rebuild either: they compare by
/// rank alone and settle, rather than handing over on every connection.
///
/// Computed once per process: the running binary's bytes never change while it
/// is executing, and hashing once avoids re-reading the binary on every check.
fn running_executable_identity() -> String {
    static IDENTITY: OnceLock<String> = OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .as_deref()
                .and_then(|running| {
                    let copy = file_identity(running)?;
                    let name = running.file_name()?.to_string_lossy();
                    Some(format!("{name}{IDENTITY_SEPARATOR}{copy}"))
                })
                .unwrap_or_else(|| "unknown".into())
        })
        .clone()
}

/// Between what the executable is called and which copy of it is running. Not
/// a character the stamp's own fields are cut on, and not one a file that gets
/// this far is named with.
const IDENTITY_SEPARATOR: char = '@';

/// What a stamp calls the executable it was made by, or `None` for one that
/// cannot say: written before the name was part of it, or written by a process
/// whose own file had already been replaced. Neither can claim to be a copy of
/// anything, so neither is ever read as the same file as another.
pub fn stamped_executable_name(stamp: &str) -> Option<&str> {
    stamp
        .trim()
        .split(':')
        .nth(4)?
        .split_once(IDENTITY_SEPARATOR)
        .map(|(name, _copy)| name)
        .filter(|name| !name.is_empty())
}

/// What tells one build apart from another that has taken its place: how big it
/// is and a content fingerprint of its bytes.
///
/// Using content rather than mtime guarantees that two byte-for-byte identical
/// copies of `muxloomd` installed in different paths (for example Homebrew's
/// `libexec/muxloomd` and `~/.local/share/muxloom/bin/muxloomd`) carry the
/// exact same generation stamp instead of handing the daemon back and forth on
/// a few milliseconds of copy-time difference.
///
/// Small files (<= 320 KiB) are hashed whole; larger binaries hash their exact
/// length plus five 64 KiB windows (head — covering Mach-O `LC_UUID` / ELF
/// build-id — 25%, 50%, 75%, and tail — covering code signatures / linkedit),
/// keeping generation checks sub-millisecond in release builds and ~10 ms even
/// on large unoptimized debug binaries.
fn file_identity(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::{Seek, SeekFrom};

    const WINDOW: usize = 64 * 1024;
    const FULL_HASH_LIMIT: u64 = (WINDOW as u64) * 5;

    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());

    let mut buffer = [0u8; WINDOW];
    if len <= FULL_HASH_LIMIT {
        loop {
            let read = file.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
    } else {
        let last = len.saturating_sub(WINDOW as u64);
        let offsets = [0, last / 4, last / 2, (last / 4) * 3, last];
        for offset in offsets {
            file.seek(SeekFrom::Start(offset)).ok()?;
            let mut filled = 0;
            while filled < WINDOW {
                let read = file.read(&mut buffer[filled..]).ok()?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            hasher.update(&buffer[..filled]);
        }
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(format!("{len}-{hex}"))
}

#[cfg(unix)]
mod platform {
    use super::{current_generation, stamped_executable_name};
    use std::{
        cmp::Reverse,
        collections::{BTreeSet, HashMap},
        fs::{self, File, OpenOptions},
        io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
        net::{Shutdown, TcpStream, ToSocketAddrs},
        os::unix::{
            fs::PermissionsExt,
            io::AsRawFd,
            net::{UnixListener, UnixStream},
            process::CommandExt,
            process::ExitStatusExt,
        },
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::{
            Arc, Condvar, Mutex, OnceLock, RwLock,
            atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use anyhow::{Context, Result, anyhow, bail};

    use crate::{
        activity::{ActivityTracker, CursorRow, Status, terminal_status},
        channel::{CHANNELS_CAPABILITY, ChannelSet},
        daemon_protocol::{
            DATA_CHUNK_SIZE, DaemonHistoryMatch, DaemonHistorySearchHit, DaemonRequest,
            DaemonResponse, DaemonSession, DaemonThread, Frame, FrameKind,
            HISTORY_SEARCH_CAPABILITY, INITIAL_STREAM_WINDOW, JSON_LZ4_CAPABILITY,
            LINEAGE_CAPABILITY, OPENCODE_THREADS_CAPABILITY, OpenStream, PARENT_ALERT_CAPABILITY,
            PROTOCOL_VERSION, ParentAlert, StreamOpened, THREADS_CAPABILITY, Trigger,
            TriggerAction, stream,
        },
        keeper,
        model::{
            AgentKind, Composer, DirectoryListing, FileEntry, FileEntryKind, FileListing,
            FilePreview, FilePreviewKind, generation_rank,
        },
        native_history::SessionFacts as NativeFacts,
        recap::extract_recap,
        relay::{RELAY_CAPABILITY, RelayQueue},
        runtime::{
            DAEMON_SESSION_PREFIX, TEMPORARY_SESSION_MARKER, classify_agent_status, composer,
            composer_text, is_temporary_session_id,
        },
        talk::{
            DIRECT_CAPABILITY, TALK_CAPABILITY, TalkAddress, TalkAuthor, TalkBatch, TalkDeliver,
            TalkDraft, TalkFilter, TalkKind, TalkMessage, TalkPage, TalkQueued, TalkScope,
            TalkStore, TalkUndelivered, TalkVoice, folded, paste_bytes, render_bounce,
            render_delivery,
        },
        terminal_session::{
            Anchor, InlineScrollback, REPLAY_COLUMNS_LIMIT, TerminalModeSnapshot,
            format_screen_state, muxloom_size_osc, page_has_content, render_history_page_with_seed,
            resize_parser, scan_terminal_modes, widest_column,
        },
    };

    const RECENT_OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
    /// The least of a session's log to render for a page, however few rows the
    /// page holds. Small enough that the shallowest ask pays about what it is
    /// worth, and large enough that a plainly written transcript fills a screen
    /// from it without reading again.
    const SCROLLBACK_SEED_BYTES_MIN: u64 = 256 * 1024;
    /// What one row of a page is guessed to have cost in the log, per column.
    /// Rows are stored as what was painted, escapes and all, so this is a
    /// starting guess and the widening below is what makes it right; it is set
    /// high enough that a page of ordinary output is reached on the first read.
    const SCROLLBACK_SEED_BYTES_PER_CELL: u64 = 16;
    /// The most of it to render. How much output a session spends per finished
    /// line varies by three orders of magnitude between agents, so the window is
    /// measured out in rows below and this only stops a log that has been
    /// growing for days from being read back to its beginning: the render costs
    /// roughly two seconds here, and an attach waits for it.
    const SCROLLBACK_SEED_BYTES_MAX: u64 = 128 * 1024 * 1024;
    /// How much of one log line a search holds at a time. A capture is not
    /// really made of lines: an agent that paints its screen puts the cursor
    /// back where it wants it instead of ending a line, so a whole session can
    /// arrive as a single line hundreds of megabytes long. Reading such a line
    /// whole to look for a word in it means holding all of it at once, and case
    /// folding it means holding it twice over again.
    const SEARCH_LINE_CHUNK: usize = 256 * 1024;
    static METADATA_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);
    /// Opening a TCP stream to a host the far end can reach. Served by the
    /// daemon, or by the bridge when it talks to a daemon too old to have it.
    const FORWARD_CAPABILITY: &str = "tcp-forward-v1";
    /// Reporting which TCP ports the far end is listening on.
    const LISTENERS_CAPABILITY: &str = "tcp-listeners-v1";
    /// Multi-viewer PTY geometry synchronization (`OSC 1337;MuxloomSize=WxH`)
    /// and sequence-gated subscriber snapshots.
    const MULTI_ATTACH_CAPABILITY: &str = "multi-attach-size-v1";
    /// How long the most recently typing viewer retains priority over passive
    /// resize requests from other simultaneously attached viewers.
    const ACTIVE_VIEWER_LEASE_MS: u64 = 10_000;
    /// The most triggers one daemon keeps at a time. Each one costs a screen
    /// render per output frame on the session it watches; a set this long is a
    /// client that stopped cleaning up after itself.
    const TRIGGER_LIMIT: usize = 64;
    /// The shortest gap a trigger may ask for between two firings.
    const TRIGGER_MIN_COOLDOWN_MS: u64 = 250;
    static TRIGGER_COUNTER: AtomicU64 = AtomicU64::new(0);
    /// How long one sender waits before it may interrupt the same session
    /// again. Typing into a session costs whoever works there their attention,
    /// and two agents answering each other would spend it in a loop.
    const DIRECT_INTERVAL_MS: u64 = 10_000;
    /// When a child that stays under its parent's notice may ask again. The
    /// first ask is an edge and fires as the classification turns; this is the
    /// reminder schedule after it - 60 seconds, then 5 minutes, then 15 - and
    /// the whole length of the leash: a fourth tell, and then silence until
    /// the child is waiting on something actually *different*. The schedule
    /// exists because one stuck screen must not become a minute-ticker at its
    /// parent: an hour of an unanswered question costs four tells, not sixty.
    const PARENT_ALERT_REMINDERS_MS: [u64; 3] = [60_000, 300_000, 900_000];
    /// How long a child has to be read as *not* waiting before whatever it is
    /// waiting on afterwards counts as a different question. A leash that any
    /// changed reading can unclip is not a leash: what a session is waiting on
    /// is read off a screen and out of a transcript, and those two disagree
    /// with each other for reasons that have nothing to do with the child -
    /// a claim dropped and retaken, a modal over the last thing said. The one
    /// thing that cannot be a misreading is the child having stopped waiting,
    /// long enough that no blink is that long.
    const PARENT_ALERT_SETTLE_MS: u64 = PARENT_ALERT_REMINDERS_MS[0];
    /// The most messages that may be waiting for sessions to be free. Past
    /// this something is queueing faster than the machine can read, and the
    /// oldest of them are already stale.
    const OUTBOX_LIMIT: usize = 128;
    /// How often a queued message looks at whether its session has finished.
    const OUTBOX_POLL: Duration = Duration::from_millis(300);
    /// How often the daemon checks for drained main Agy sessions to fail over.
    const DRAIN_CHECK_POLL: Duration = Duration::from_secs(1);
    /// Minimum PTY quiet stretch after a turn stops before triggering Agy
    /// quota-drain failover, so the CLI finishes rendering its stop banner.
    const DRAIN_FAILOVER_QUIET_MS: u64 = 1_500;
    /// Minimum interval between automatic drain failovers on one session id.
    const DRAIN_FAILOVER_COOLDOWN_MS: u64 = 15_000;
    /// How long an unsent draft may sit unchanged before a queued message
    /// stops waiting for it: a box still changing has somebody typing into it,
    /// and typing behind them would fold our message into theirs; a box that
    /// has stopped changing is a draft nobody is coming back to, and holding a
    /// waiting message for it any longer is stranger than delivering.
    const DELIVER_STALE_DRAFT_MS: u64 = 15_000;
    /// How often a session's runtime is asked what it has been writing about
    /// itself. Soon enough that a finished turn shows up under the session
    /// while whoever asked for it is still looking, rarely enough that the
    /// reading costs nothing.
    const NATIVE_POLL: Duration = Duration::from_secs(5);
    /// How long a session must have been quiet, after answering something it
    /// was asked and writing none of it down, before muxloom takes it to be
    /// writing somewhere else. Clearing a conversation does exactly that: the
    /// old transcript is closed where it stands and a new one begins. The wait
    /// is what lets a transcript that is slow to be flushed catch up.
    const NATIVE_CLAIM_STALE_MS: u64 = 60_000;
    /// How many folder re-scans one claim may ask for while it is still a
    /// timing guess - a claim never weighed against the transcript's own
    /// first words. A crossed pair needs one round where both transcripts
    /// have said their first thing and both sessions know what they were
    /// asked; a transcript that says nothing at all is answered by the
    /// screen, not by asking the folder forever.
    const NATIVE_CLAIM_CHECK_LOOKS: u8 = 4;
    /// How long a write to a client may make no progress at all before that
    /// client is taken to be gone.
    ///
    /// A session's frames are written by the thread reading its keeper, and that
    /// thread is the one draining the PTY. A dashboard that stops reading -
    /// suspended, or on a link that died without saying so - fills its socket,
    /// which stops that thread, which fills the keeper's, which stops the keeper
    /// reading the PTY, which blocks the agent on its own output. So the agent
    /// freezes because somebody stopped watching it, and nothing times out.
    ///
    /// The window has to be wide enough for a real link carrying a real frame -
    /// a screen snapshot, a page of history, a file - and it only ever elapses
    /// where not one byte moved in all of it.
    const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(20);

    #[derive(Debug, Clone)]
    pub struct DaemonPaths {
        pub root: PathBuf,
        pub socket: PathBuf,
        pub pid: PathBuf,
        /// Held open and locked for as long as a daemon serves this directory,
        /// and never removed. See [`hold_the_serving_lock`].
        pub lock: PathBuf,
        pub log: PathBuf,
        pub generation: PathBuf,
        /// Which generation a newer build has asked to replace, and when it
        /// first asked. See [`handover_ask_age`].
        pub handover: PathBuf,
        pub history: PathBuf,
        pub sessions: PathBuf,
        pub keepers: PathBuf,
        /// One working directory per temporary session, made when it launches
        /// and removed with it. A Temporal Chat is a scratch pad, so it gets a
        /// scratch folder rather than moving into whichever project happened to
        /// be selected when it was started.
        pub scratch: PathBuf,
        pub triggers: PathBuf,
        pub talk: PathBuf,
        pub outbox: PathBuf,
        /// The channels an agent here may speak to a human through, as the last
        /// controller round left them. Secrets, so `0600` and never on the
        /// board.
        pub channels: PathBuf,
        /// Where a serving daemon keeps the copy of itself it starts keepers
        /// from, so a package manager cannot take that ability away from it
        /// mid-life. See `keeper_executable_for`.
        pub bin: PathBuf,
    }

    impl DaemonPaths {
        pub fn discover() -> Result<Self> {
            if let Some(path) = std::env::var_os("MUXLOOMD_STATE_DIR") {
                return Ok(Self::under(PathBuf::from(path)));
            }
            Self::the_machines_own()
        }

        /// Where a muxloom on this machine looks when it was not told
        /// otherwise: the one state directory every other muxloom here finds.
        pub fn the_machines_own() -> Result<Self> {
            let root = if let Some(path) = std::env::var_os("XDG_STATE_HOME") {
                PathBuf::from(path).join("muxloom")
            } else {
                let home = crate::config::real_home_dir_option().context("HOME is not set")?;
                home.join(".local/state/muxloom")
            };
            Ok(Self::under(shorter_canonical_path(&root)))
        }

        /// Whether this daemon is serving that directory. One serving anywhere
        /// else was handed somewhere to run — a test, an experiment — and the
        /// sessions in it are nobody else's business, however it was started.
        pub fn is_the_machines_own(&self) -> bool {
            let Ok(machines) = Self::the_machines_own() else {
                return false;
            };
            let settle =
                |path: &PathBuf| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            settle(&machines.root) == settle(&self.root)
        }

        pub fn under(root: PathBuf) -> Self {
            Self {
                socket: root.join("muxloomd.sock"),
                pid: root.join("muxloomd.pid"),
                lock: root.join("muxloomd.lock"),
                log: root.join("muxloomd.log"),
                generation: root.join("muxloomd.generation"),
                handover: root.join("muxloomd.handover"),
                history: root.join("history"),
                sessions: root.join("sessions"),
                keepers: root.join("keepers"),
                scratch: root.join("scratch"),
                triggers: root.join("triggers.json"),
                outbox: root.join("talk/outbox.json"),
                talk: root.join("talk"),
                channels: crate::channel::path_in(&root),
                bin: root.join("bin"),
                root,
            }
        }

        fn prepare(&self) -> Result<()> {
            fs::create_dir_all(&self.root)
                .with_context(|| format!("failed to create {}", self.root.display()))?;
            fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))?;
            fs::create_dir_all(&self.history)?;
            fs::set_permissions(&self.history, fs::Permissions::from_mode(0o700))?;
            fs::create_dir_all(&self.sessions)?;
            fs::set_permissions(&self.sessions, fs::Permissions::from_mode(0o700))?;
            fs::create_dir_all(&self.keepers)?;
            fs::set_permissions(&self.keepers, fs::Permissions::from_mode(0o700))?;
            fs::create_dir_all(&self.scratch)?;
            fs::set_permissions(&self.scratch, fs::Permissions::from_mode(0o700))?;
            fs::create_dir_all(&self.bin)?;
            fs::set_permissions(&self.bin, fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
    }

    struct DaemonState {
        started: Instant,
        clients: AtomicUsize,
        /// Held for reading by everything that starts work the drain must not
        /// cut in half -- taking a client, launching a session -- and for
        /// writing by the decision to drain. Readers do not exclude each
        /// other: a launch is slow, and it used to keep every connection
        /// arriving behind it waiting on the fork, the seeding and the
        /// metadata sync, which on a machine full of agents is every MCP call
        /// made while somebody starts a session.
        client_gate: RwLock<()>,
        /// One launch at a time. A session id is checked for being free and
        /// then taken, and two launches naming the same one both have to be
        /// able to see the other's answer.
        launch_gate: Mutex<()>,
        draining: AtomicBool,
        /// Whether a newer build has asked for this daemon's place and is
        /// waiting for a moment when taking it costs nothing.
        retiring: AtomicBool,
        /// How many requests are being answered right now. A daemon that stops
        /// mid-answer leaves whoever asked with an error, so retirement waits
        /// for this to reach zero.
        in_flight: AtomicUsize,
        shutdown: AtomicBool,
        next_subscriber: AtomicU64,
        sessions: Mutex<HashMap<String, Arc<ManagedSession>>>,
        persisted_sessions: Mutex<HashMap<String, Arc<PersistedSession>>>,
        paths: DaemonPaths,
        keeper_mode: KeeperMode,
        /// The file a keeper is started from, settled once while this daemon
        /// still knows where its own binary is.
        keeper_executable: PathBuf,
        /// Standing watches on session screens, kept for whoever armed them.
        triggers: Mutex<Vec<ArmedTrigger>>,
        /// How many triggers exist at all. Session readers see every byte a
        /// PTY produces, so the common case — a daemon with no triggers —
        /// must cost one relaxed load and nothing else.
        armed: AtomicUsize,
        /// This machine's talk board, opened the first time anything asks for
        /// it: a daemon nobody collaborates through never writes one.
        talk: OnceLock<Arc<TalkStore>>,
        /// Direct messages waiting for the sessions they are addressed to to
        /// be free, oldest first.
        outbox: Mutex<Vec<TalkQueued>>,
        /// How many of those there are, so the drainer knows whether it still
        /// has anything to do without taking the lock.
        pending: AtomicUsize,
        /// Whether a thread is already watching the outbox.
        draining_outbox: AtomicBool,
        /// When each sender last reached each session, for the rate limit that
        /// keeps one agent from typing into another in a loop.
        directs: Mutex<HashMap<String, u64>>,
        /// Work this machine's agents have asked an attached controller to do
        /// for them, because it reaches machines this daemon cannot. Held in
        /// memory only: a job outlives neither the daemon nor the minute it
        /// was asked in.
        relay: Mutex<RelayQueue>,
        /// The channels an agent on this machine may reach a human through,
        /// pushed here by a controller and kept on disk so a restart does not
        /// leave the machine mute until the next round.
        channels: Mutex<ChannelSet>,
        /// What agents here have put in front of the human, waiting for a
        /// dashboard to come round and take them. In memory only, and bounded:
        /// a receipt nobody collected is a reply nobody is going to send.
        receipts: Mutex<Vec<crate::channel::ChannelReceipt>>,
    }

    /// A stored trigger plus the edge state that decides when it fires.
    struct ArmedTrigger {
        spec: Trigger,
        /// Whether the pattern was on screen the last time this was looked at.
        /// A match fires on the way in, so a pattern that simply stays there —
        /// a prompt nobody answered — fires once rather than forever.
        matched: bool,
    }

    /// How a launch obtains its keeper. Real daemons spawn the detached
    /// `muxloomd keeper` process that outlives them; tests run the identical
    /// keeper loop on a thread so `cargo test` never needs to exec a binary
    /// that is not the one under test.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum KeeperMode {
        Process,
        /// Only tests construct this; a serving daemon always spawns the real
        /// detached keeper.
        #[cfg_attr(not(test), allow(dead_code))]
        InProcess,
    }

    struct PersistedSession {
        metadata: Mutex<DaemonSession>,
        history_path: PathBuf,
        metadata_path: PathBuf,
        /// Whether this record's file has been deleted on purpose. See
        /// [`PersistedSession::persist`].
        discarded: Mutex<bool>,
        line_count: OnceLock<usize>,
        columns: u16,
        rows: u16,
    }

    struct ManagedSession {
        metadata: Mutex<DaemonSession>,
        /// Writer half toward the keeper process that owns the PTY, the child,
        /// and the history append. The daemon is only this session's current
        /// client; it can disconnect — or die — without ending the session.
        keeper: Mutex<UnixStream>,
        /// When the PTY last produced output (epoch ms), as *this daemon*
        /// heard it. A screen says what a session is doing only while
        /// something vouches that it is the screen the session has now, and
        /// that something is having heard it. A launch has, from the child's
        /// first byte; an adoption has not, and starts at `0`, because the
        /// screen it was handed was replayed out of the capture and may be
        /// drawing a turn that ended an hour ago.
        last_output: AtomicU64,
        /// When something was last typed into the session (epoch ms), by
        /// anyone - a person at a dashboard, another agent, a trigger. Unlike
        /// output, this only moves when a turn is actually asked for, which is
        /// what tells a session that is thinking apart from one that has been
        /// started over somewhere else.
        last_input: AtomicU64,
        /// When a turn was last asked for: the last input that carried an
        /// Enter. Arrow keys, an Escape, a Tab cycling through a dialog all
        /// move `last_input` and put nothing in any transcript, and they
        /// are exactly what a person does to a session that is sitting
        /// idle - so it is this clock, not that one, that says whether the
        /// words went past the transcript the session was matched to.
        last_submission: AtomicU64,
        subscribers: Mutex<HashMap<u64, Subscriber>>,
        /// Serializes concurrent `resize` calls so `columns`/`rows`,
        /// `self.screen`, and the keeper PTY stay consistent without holding
        /// `self.screen` across blocking keeper I/O.
        resize_lock: Mutex<()>,
        screen: Mutex<vt100::Parser>,
        /// How many times the grid has been changed. Bumped under [`Self::screen`]
        /// by the only two things that can change it -- output arriving and a
        /// resize -- so a count read while holding that lock names the picture
        /// the lock is holding.
        screen_seq: AtomicU64,
        /// The last laying-out of the grid as text, and the count it was taken
        /// at. See [`ManagedSession::visible_screen`].
        screen_text: Mutex<Option<(u64, Arc<str>)>>,
        /// Tracks the scroll region the session has, so an attach snapshot can
        /// hand the client the same `DECSTBM` the app left behind.
        inline: Mutex<InlineScrollback>,
        /// What the session is doing, read off the bytes it writes: the
        /// title, the paint rate, the cursor, the bell. See [`crate::activity`].
        activity: Mutex<ActivityTracker>,
        /// The text last read out of this session's composer box, and the
        /// epoch-ms when it last changed. The outbox path reads it on every
        /// pass to age an unsent draft: a box that keeps changing has someone
        /// typing, and a box that has stopped is a draft we may deliver over.
        draft_watch: Mutex<Option<(String, u64)>>,
        /// The first substantial submission typed into this session, as the
        /// daemon itself heard it. What a runtime records as the first thing
        /// the person said in a transcript is the same text, so a session
        /// carrying this can check its claim against content rather than
        /// timing. Recorded once, while it is still `None`: the opening words
        /// are what identify a conversation, and later input is somebody
        /// else's sentence.
        first_prompt: Mutex<Option<String>>,
        /// Whether this session can still hear its own opening at all. Only
        /// a session this daemon spawned has its first input ahead of it; an
        /// adopted session's opening lies in the past whatever its metadata
        /// says, and a payload the new daemon hears must never pose as it.
        first_prompt_armed: AtomicBool,
        /// Set on adoption only: this daemon rebuilt the screen by replaying a
        /// bounded tail of history into a fresh parser, so what it holds is a
        /// partial frame for an app that differential-renders. The first
        /// attach must force the app to repaint instead of shipping the
        /// snapshot; the attach consumes the flag.
        screen_rebuilt: AtomicBool,
        /// The last thing the agent was seen to say, for a runtime that keeps
        /// no transcript of its own. Its answer scrolls off the screen long
        /// before it stops being the last word on the session, so the reading
        /// is kept rather than taken again from whatever is on screen now.
        screen_recap: Mutex<Option<String>>,
        /// Whether the final reading has been taken off a stopped session's
        /// screen. Nothing paints a session that has died or been archived, so
        /// the picture is finished and one reading of it is every reading of
        /// it — but the record stays in the map for as long as the daemon
        /// lives, and every round that lists it used to lay that same grid out
        /// as text again.
        screen_settled: AtomicBool,
        /// What a `notify` trigger left for whoever looks next. It reads as an
        /// attention reason until someone types into the session, which is the
        /// one signal that the message was seen.
        notice: Mutex<Option<String>>,
        /// An attention edge for this session's parent that no controller has
        /// carried yet. Set when `note_parent_alert` claims a tell, cleared
        /// when that tell is handed over.
        alert_pending: AtomicBool,
        /// The edge currently nagging about, if this session ever had one:
        /// *which* question it is (the reason and the last thing said - the
        /// pair that says whether it changed), how many tells that pair has
        /// had, and when the last one was claimed. Replaced the moment either
        /// half changes - the ceiling is silence *until something new*, not
        /// silence forever.
        alert_edge: Mutex<Option<AlertEdge>>,
        /// The transcript the runtime in this session is writing about itself,
        /// once the folder has been looked at.
        native: Mutex<NativeLink>,
        history_path: PathBuf,
        metadata_path: PathBuf,
        /// Whether this session's record has been deleted on purpose. See
        /// [`ManagedSession::persist_metadata`].
        discarded: Mutex<bool>,
        /// Held from the snapshot a record write is taken from until the write
        /// lands, so two writes land in the order their snapshots were taken.
        /// See [`ManagedSession::persist_metadata`].
        persisting: Mutex<()>,
        archived: AtomicBool,
        /// Lines this daemon has counted itself, one per newline it recorded.
        line_count: AtomicUsize,
        /// How much log the session already had before this daemon started
        /// counting, and how many lines were in it once anybody has needed to
        /// know. A daemon adopts a running session across a handover, and
        /// revives an archived one onto the log it left behind; either way the
        /// count above begins at nothing while the log behind it may be six
        /// hundred megabytes long, and a raw page reports and bounds itself by
        /// the total. Under-report it and the scrollback ends a screen or two
        /// above the bottom - everything older than the handover unreachable,
        /// on a session that plainly has it.
        ///
        /// Counting it costs a pass over those bytes, so it waits until a read
        /// asks, and is kept once taken: nothing appends before this mark.
        inherited_bytes: u64,
        inherited_lines: OnceLock<usize>,
        columns: AtomicU16,
        rows: AtomicU16,
        /// Monotonic generation incremented on every PTY resize so delayed
        /// adoption-repaint restores never overwrite a newer viewer resize.
        resize_gen: AtomicU64,
        /// True once the currently running child process has emitted at least
        /// one byte of live output (as opposed to history replayed at `at == 0`
        /// during adoption or in-place revival).
        live_output_heard: AtomicBool,
        /// True once the currently running child process has drawn a ready
        /// composer of its own (guarded by [`Self::live_screen`] across an
        /// in-place revival so replayed history never satisfies it early).
        live_composer_ready: AtomicBool,
        /// Temporary clean parser used only on an in-place revival until
        /// [`Self::live_composer_ready`] turns true, keeping replayed history
        /// from masquerading as the new process's prompt box.
        live_screen: Mutex<Option<vt100::Parser>>,
        /// Latched when the user sends a manual interrupt (`Esc` or `Ctrl+C`),
        /// and cleared only on the next prompt submission. Prevents automatic
        /// quota-drain failover from firing on a user-stopped turn.
        manual_stop_latched: AtomicBool,
        /// True once a turn has run or a prompt has been submitted during this
        /// process's lifetime and has not yet been handled or manually stopped.
        turn_active_since_submit: AtomicBool,
        /// The [`Self::screen_seq`] value already inspected for quota drain, so
        /// an unchanged idle screen is never re-evaluated.
        drain_handled_seq: AtomicU64,
        /// Epoch milliseconds of the last automatic quota-drain failover on
        /// this session id.
        last_drain_failover_ms: AtomicU64,
        /// Launch recipe kept on Agy sessions so automatic quota-drain failover
        /// can restart the conversation under `--resume` in a healthy profile.
        agy_launch: Option<AgyLaunchTemplate>,
    }

    #[derive(Clone)]
    struct AgyLaunchTemplate {
        executable: String,
        base_args: Vec<String>,
        environment: Vec<(String, String)>,
    }

    impl AgyLaunchTemplate {
        fn default_agy() -> Self {
            Self {
                executable: "agy".into(),
                base_args: vec!["--mode".into(), "auto".into()],
                environment: Vec::new(),
            }
        }
    }

    fn strip_agy_session_args(args: &[String]) -> Vec<String> {
        let mut out = Vec::with_capacity(args.len());
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            if matches!(
                arg.as_str(),
                "--resume" | "-r" | "--conversation" | "--prompt-interactive" | "-i"
            ) {
                let _ = iter.next();
                continue;
            }
            if arg.starts_with("--resume=")
                || arg.starts_with("--conversation=")
                || arg.starts_with("--prompt-interactive=")
            {
                continue;
            }
            out.push(arg.clone());
        }
        out
    }

    fn clean_agy_template_env(
        environment: &[(String, String)],
        profiles_root: &Path,
    ) -> Vec<(String, String)> {
        environment
            .iter()
            .filter(|(k, v)| {
                if matches!(
                    k.as_str(),
                    "MUXLOOM_PROFILE"
                        | "MUXLOOM_PROFILE_AUTO"
                        | "MUXLOOM_REAL_HOME"
                        | crate::profiles::AGY_FORCE_FILE_TOKEN_STORAGE_ENV
                ) {
                    return false;
                }
                if k == "HOME" && Path::new(v).starts_with(profiles_root) {
                    return false;
                }
                !crate::permissions::SESSION_ENVIRONMENT.contains(&k.as_str())
            })
            .cloned()
            .collect()
    }

    fn input_is_manual_interrupt(bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        // Strip bracketed-paste spans (`\x1b[200~ ... \x1b[201~`) so pasted
        // text or paste framing never counts as an interactive Esc / Ctrl+C.
        const PASTE_START: &[u8] = b"\x1b[200~";
        const PASTE_END: &[u8] = b"\x1b[201~";
        let mut outside = Vec::with_capacity(bytes.len());
        let mut cursor = 0usize;
        while cursor < bytes.len() {
            if bytes[cursor..].starts_with(PASTE_START) {
                cursor += PASTE_START.len();
                if let Some(end_rel) = bytes[cursor..]
                    .windows(PASTE_END.len())
                    .position(|window| window == PASTE_END)
                {
                    cursor += end_rel + PASTE_END.len();
                } else {
                    break;
                }
            } else {
                outside.push(bytes[cursor]);
                cursor += 1;
            }
        }
        if outside.is_empty() {
            return false;
        }
        outside.contains(&0x03) || outside.iter().all(|&byte| byte == 0x1b)
    }

    /// One waiting state a parent has been told about, as far as the alerting
    /// machine remembers it. While both keys hold, the child sits on the same
    /// question, and tells about it run out: the first, then the reminders of
    /// `PARENT_ALERT_REMINDERS_MS`, then nothing until a key changes over a
    /// child that has been seen free in between.
    struct AlertEdge {
        reason_key: String,
        recap_key: String,
        told: u32,
        last_claimed_at: u64,
        /// When the stretch of *not* waiting this child is in began, or 0 while
        /// it is waiting. A stretch that reaches `PARENT_ALERT_SETTLE_MS` is
        /// what makes the next question a new one.
        free_since: u64,
    }

    /// What a session knows about the transcript its runtime keeps.
    ///
    /// The runtime names the conversation and records every turn of it, which
    /// is a far better account of the session than anything scraped off the
    /// screen. Finding out *which* transcript is a matching problem - several
    /// agents can be running in one folder - so a session holds on to its
    /// answer rather than deciding again every round.
    #[derive(Default)]
    struct NativeLink {
        /// The thread the launch was told to reopen, taken from the command
        /// line the daemon ran.
        seed: Option<String>,
        /// The transcript this session was matched to.
        claim: Option<NativeClaim>,
        /// Transcripts it has been moved off - a conversation cleared with
        /// `/clear` leaves one behind - and must not drift back onto.
        abandoned: Vec<String>,
        /// When the folder was last looked through on this session's behalf.
        /// Listing a directory is the expensive half of this, and a session
        /// that has said nothing since cannot have begun writing anything.
        scanned_at: u64,
        /// Whether the current claim has been weighed against the first
        /// words both accounts keep - what this session was asked and what
        /// the transcript says the person said first. A claim that has not
        /// is a timing guess, and two siblings started together are exactly
        /// what timing gets wrong: each can end up named by the other's
        /// conversation, invisibly from inside a claimed session, because a
        /// folder where every session is claimed is never looked through
        /// again on its own.
        claim_checked: bool,
        /// Re-scans spent checking it. A guess stops asking after the bound
        /// whether the transcript ever said its first words; the cost of
        /// being wrong there is a title read off the screen, and the cost of
        /// asking forever is listing the folder every round.
        claim_looks: u8,
    }

    struct NativeClaim {
        id: String,
        path: PathBuf,
        /// The file's modification time when it was last read, so a transcript
        /// that has not grown is not read again.
        read_at: u64,
        title: Option<String>,
        recap: Option<String>,
    }

    #[derive(Clone)]
    struct Subscriber {
        client_id: u64,
        stream_id: u32,
        writer: Arc<Mutex<UnixStream>>,
        after_seq: u64,
        columns: u16,
        rows: u16,
        last_active_ms: u64,
    }

    enum ClientStream {
        Pty {
            session: Arc<ManagedSession>,
            subscriber_id: u64,
        },
        Upload {
            file: File,
            temporary_path: PathBuf,
            destination: PathBuf,
            remaining: u64,
        },
        Tcp {
            socket: TcpStream,
        },
    }

    #[derive(Default)]
    struct StreamFlow {
        credits: Mutex<HashMap<u32, u64>>,
        changed: Condvar,
        closed: AtomicBool,
    }

    impl StreamFlow {
        fn open(&self, stream_id: u32) {
            self.credits
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(stream_id, u64::from(INITIAL_STREAM_WINDOW));
        }

        fn add(&self, stream_id: u32, credit: u32) {
            if let Some(current) = self
                .credits
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get_mut(&stream_id)
            {
                *current = current.saturating_add(u64::from(credit));
                self.changed.notify_all();
            }
        }

        fn consume(&self, stream_id: u32, bytes: usize) -> Result<()> {
            let mut credits = self
                .credits
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while credits.get(&stream_id).copied().unwrap_or(0) < bytes as u64 {
                if self.closed.load(Ordering::Acquire) {
                    bail!("stream connection closed");
                }
                credits = self
                    .changed
                    .wait(credits)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if let Some(current) = credits.get_mut(&stream_id) {
                *current -= bytes as u64;
            }
            Ok(())
        }

        fn close(&self, stream_id: u32) {
            self.credits
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&stream_id);
        }

        fn disconnect(&self) {
            self.closed.store(true, Ordering::Release);
            self.changed.notify_all();
        }
    }

    impl DaemonState {
        fn new(paths: DaemonPaths, keeper_mode: KeeperMode) -> Self {
            let persisted_sessions = recover_persisted_sessions(&paths);
            let triggers = load_triggers(&paths.triggers);
            let armed = AtomicUsize::new(triggers.len());
            let outbox = load_outbox(&paths.outbox);
            let pending = AtomicUsize::new(outbox.len());
            let channels = ChannelSet::read(&paths.channels);
            let keeper_executable = keeper_executable_for(&paths, keeper_mode);
            // Agy's history is read from every profile's home, wherever in
            // this process it is read.
            crate::profiles::install(paths.root.join("profiles"));
            Self {
                started: Instant::now(),
                clients: AtomicUsize::new(0),
                client_gate: RwLock::new(()),
                launch_gate: Mutex::new(()),
                draining: AtomicBool::new(false),
                retiring: AtomicBool::new(false),
                in_flight: AtomicUsize::new(0),
                shutdown: AtomicBool::new(false),
                next_subscriber: AtomicU64::new(1),
                sessions: Mutex::new(HashMap::new()),
                persisted_sessions: Mutex::new(persisted_sessions),
                paths,
                keeper_mode,
                keeper_executable,
                triggers: Mutex::new(triggers),
                armed,
                talk: OnceLock::new(),
                outbox: Mutex::new(outbox),
                pending,
                draining_outbox: AtomicBool::new(false),
                directs: Mutex::new(HashMap::new()),
                relay: Mutex::new(RelayQueue::default()),
                channels: Mutex::new(channels),
                receipts: Mutex::new(Vec::new()),
            }
        }

        /// The talk board, opening it if this is the first time. A failure is
        /// worth reporting to whoever asked rather than at startup: everything
        /// else the daemon does works without a board.
        fn talk(&self) -> Result<Arc<TalkStore>> {
            if let Some(store) = self.talk.get() {
                return Ok(store.clone());
            }
            let store = Arc::new(TalkStore::open(self.paths.talk.clone())?);
            Ok(self.talk.get_or_init(|| store).clone())
        }

        /// Write the outbox out. Called while holding the outbox lock, for the
        /// same reason the triggers are: a message the file still claims is
        /// waiting would be delivered twice by the next generation.
        fn save_outbox(&self, queue: &[TalkQueued]) {
            self.pending.store(queue.len(), Ordering::Relaxed);
            if let Err(error) = write_outbox(&self.paths.outbox, queue) {
                eprintln!("muxloomd could not persist its message queue: {error:#}");
            }
        }

        /// Write the triggers out. Called while holding the trigger lock, so
        /// the file never records a set the daemon does not hold.
        fn save_triggers(&self, triggers: &[ArmedTrigger]) {
            let specs: Vec<&Trigger> = triggers.iter().map(|armed| &armed.spec).collect();
            if let Err(error) = write_triggers(&self.paths.triggers, &specs) {
                eprintln!("muxloomd could not persist its triggers: {error:#}");
            }
        }

        /// Drop every trigger armed on a session that no longer exists. A
        /// pattern can never reach a screen that is gone, so keeping them
        /// would only leave the file growing across restarts.
        fn drop_triggers_for(&self, session_id: &str) {
            let mut triggers = self
                .triggers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let before = triggers.len();
            triggers.retain(|armed| armed.spec.session_id != session_id);
            if triggers.len() == before {
                return;
            }
            self.armed.store(triggers.len(), Ordering::Relaxed);
            self.save_triggers(&triggers);
        }
    }

    /// The triggers a previous daemon left behind. A file that cannot be read
    /// is not worth refusing to serve over: the sessions matter more, and the
    /// next write replaces it.
    fn load_triggers(path: &Path) -> Vec<ArmedTrigger> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(_) => return Vec::new(),
        };
        match serde_json::from_str::<Vec<Trigger>>(&text) {
            Ok(triggers) => triggers
                .into_iter()
                .map(|spec| ArmedTrigger {
                    spec,
                    // Nothing has been looked at yet, and the screens are
                    // whatever the sessions were left showing. Starting
                    // unmatched would fire every trigger whose pattern is
                    // still on screen the moment output resumes; starting
                    // matched waits for the pattern to arrive again.
                    matched: true,
                })
                .collect(),
            Err(error) => {
                eprintln!("muxloomd could not read {}: {error}", path.display());
                Vec::new()
            }
        }
    }

    fn write_triggers(path: &Path, triggers: &[&Trigger]) -> Result<()> {
        let text = serde_json::to_string_pretty(triggers)?;
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, text)
            .with_context(|| format!("failed to write {}", temporary.display()))?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, path)
            .with_context(|| format!("failed to replace {}", path.display()))?;
        Ok(())
    }

    /// Arm a trigger, replacing one with the same id. The session has to
    /// exist: a watch on a name nothing answers to would sit in the file
    /// forever, and the client that asked would never learn why.
    fn set_trigger(state: &DaemonState, mut trigger: Trigger) -> Result<Trigger> {
        if trigger.pattern.trim().is_empty() {
            bail!("a trigger needs a pattern to watch for");
        }
        let session = daemon_session(state, &trigger.session_id)?;
        if trigger.id.trim().is_empty() {
            trigger.id = format!(
                "trg-{:x}-{:x}",
                now_ms(),
                TRIGGER_COUNTER.fetch_add(1, Ordering::Relaxed)
            );
        }
        trigger.created_at = now_ms();
        trigger.cooldown_ms = trigger.cooldown_ms.max(TRIGGER_MIN_COOLDOWN_MS);
        trigger.last_fired_at = None;
        trigger.fires = 0;
        // What is on screen already is what the client just read. A trigger
        // waits for its pattern to arrive, so text that is there when it is
        // armed counts as seen rather than as an immediate match.
        let matched = session
            .visible_screen()
            .to_lowercase()
            .contains(&trigger.pattern.to_lowercase());
        let mut triggers = state
            .triggers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let armed = ArmedTrigger {
            spec: trigger.clone(),
            matched,
        };
        match triggers
            .iter_mut()
            .find(|existing| existing.spec.id == trigger.id)
        {
            Some(existing) => *existing = armed,
            None => {
                if triggers.len() >= TRIGGER_LIMIT {
                    bail!(
                        "this machine already holds {TRIGGER_LIMIT} triggers; delete one before \
                         arming another"
                    );
                }
                triggers.push(armed);
            }
        }
        state.armed.store(triggers.len(), Ordering::Relaxed);
        state.save_triggers(&triggers);
        Ok(trigger)
    }

    /// Whether an armed trigger fires on a frame whose screen does (`hit`) or
    /// does not carry its pattern.
    ///
    /// A trigger fires on the way *into* a match: text already on the screen
    /// when it was armed never counts, and a screen that goes on showing the
    /// match does not fire it again. The cooldown then debounces a pattern
    /// that flickers in and out — a shell prompt scrolling past, say.
    fn trigger_fires(armed: &ArmedTrigger, hit: bool, now: u64) -> bool {
        hit && !armed.matched
            && !armed
                .spec
                .last_fired_at
                .is_some_and(|last| now.saturating_sub(last) < armed.spec.cooldown_ms)
    }

    /// The bytes a `send_input` trigger types back into a session.
    ///
    /// This is the control surface's `build_input` in another door, so the text
    /// is framed the same way: a runtime that reads text and Enter together as
    /// one paste gets it bracketed, and the Enter after it stays a keystroke.
    /// Typed raw to one of those, a long trigger text is left sitting unsent in
    /// the prompt — and the trigger that typed it is already fired and gone.
    fn trigger_input(kind: Option<AgentKind>, text: &str, submit: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        if !text.is_empty() {
            if kind.is_some_and(AgentKind::brackets_paste) {
                bytes.extend(paste_bytes(text, false));
            } else {
                bytes.extend_from_slice(text.as_bytes());
            }
        }
        if submit {
            bytes.push(b'\r');
        }
        bytes
    }

    /// Look at one session's screen for the triggers armed on it, and run what
    /// matched. Runs on that session's reader thread, after the bytes have
    /// reached the screen, so a trigger sees exactly the text the attention
    /// classification and `read_screen` see.
    fn fire_triggers(state: &DaemonState, session: &ManagedSession, session_id: &str) {
        // Whether anything watches this session at all is the cheap question,
        // and it is asked on the thread draining that session's PTY, for every
        // piece of output it produces.
        let watched = {
            let triggers = state
                .triggers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            triggers
                .iter()
                .any(|armed| armed.spec.session_id == session_id)
        };
        if !watched {
            return;
        }
        // Only now, with a trigger known to be watching, is rendering the
        // screen worth it - and it is rendered with the trigger list let go
        // of. That list is one list for the whole machine: every watched
        // session's reader thread walks it, and so does every arm, list and
        // delete. Laying one session's screen out as text while holding it is
        // how one busy session's output comes to wait on another's.
        let screen = session.visible_screen().to_lowercase();
        let rendered_at = now_ms();
        let mut fired = Vec::new();
        {
            let mut triggers = state
                .triggers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = now_ms();
            let mut changed = false;
            triggers.retain_mut(|armed| {
                if armed.spec.session_id != session_id {
                    return true;
                }
                // Armed while this render was being taken, or after it: it
                // was primed against a picture of the screen at least as new
                // as this one, and judging it against an older picture is how
                // text that was already there when it was armed would read as
                // having just arrived - and fire. It waits for the next piece
                // of output, which is a frame away.
                if armed.spec.created_at >= rendered_at {
                    return true;
                }
                let hit = screen.contains(&armed.spec.pattern.to_lowercase());
                let fires = trigger_fires(armed, hit, now);
                armed.matched = hit;
                if !fires {
                    return true;
                }
                armed.spec.last_fired_at = Some(now);
                armed.spec.fires += 1;
                changed = true;
                fired.push(armed.spec.clone());
                !armed.spec.once
            });
            if changed {
                state.armed.store(triggers.len(), Ordering::Relaxed);
                state.save_triggers(&triggers);
            }
        }
        // Outside the lock: an action writes to the keeper, and a trigger set
        // must never be held across a write to a session. Every trigger that
        // just fired was armed on this one session, so the runtime that decides
        // how its text is framed is read once.
        if fired.is_empty() {
            return;
        }
        let kind = session.snapshot().kind.parse::<AgentKind>().ok();
        for spec in fired {
            match spec.action {
                TriggerAction::SendInput { text, submit } => {
                    let bytes = trigger_input(kind, &text, submit);
                    if let Err(error) = session.write_input(&bytes) {
                        eprintln!("muxloomd trigger {} could not type: {error:#}", spec.id);
                    }
                }
                TriggerAction::Notify { text } => session.set_notice(text),
            }
        }
    }

    /// Put a direct message in front of a session on this machine, or queue it
    /// until that session is free enough to read one.
    ///
    /// The message is filed on the board whichever way it goes, and before it
    /// is typed anywhere: a direct message is something that was said, and the
    /// board is where the other agents — and the person watching them — find
    /// out what they have been telling each other.
    fn deliver_direct(
        state: &Arc<DaemonState>,
        mut draft: TalkDraft,
        deliver: TalkDeliver,
        reply_expected: bool,
        submit: bool,
    ) -> Result<(TalkMessage, String, Option<String>)> {
        let to = draft
            .to
            .clone()
            .context("a direct message needs the session it is for")?;
        let session = daemon_session(state, &to.session_id)?;
        let snapshot = session.snapshot();
        let kind = snapshot.kind.parse::<AgentKind>().ok();
        let Some(kind) = kind.filter(|kind| *kind != AgentKind::Terminal) else {
            bail!(
                "session {} is a terminal, and there is nobody in it to read a message: type into \
                 a shell with send_input",
                to.session_id
            );
        };
        if snapshot.dead || snapshot.archived {
            bail!(
                "session {} has ended, so nothing there can be told",
                to.session_id
            );
        }
        rate_limit_direct(state, &draft, &to.session_id)?;
        draft.kind = TalkKind::Direct;
        let talk = state.talk()?;
        let here = talk.origin();
        let message = talk.post(draft)?;
        if deliver == TalkDeliver::Inbox {
            return Ok((message, "inbox".into(), None));
        }
        let body = render_delivery(&message, reply_expected, &here);
        // Whether this can go in is a question about the prompt box, not about
        // whether a turn is running: an empty box takes a paste whole and the
        // agent reads it when the turn it is in the middle of ends. What cannot
        // take one is a box holding a sentence nobody has sent, and a screen
        // with no box on it at all.
        //
        // For Agy, mid-turn auto deliveries queue in the outbox so Agy's
        // PreInvocation/Stop hooks can inject them into the trajectory without
        // colliding with its BubbleTea composer redraws (`deliver: "now"` /
        // `immediate: true` still types immediately).
        let composer = snapshot.composer.unwrap_or(Composer::Ready);
        let queued = TalkQueued {
            message_id: message.id.clone(),
            session_id: to.session_id.clone(),
            body,
            queued_at: now_ms(),
            deliver,
            // Only a sender that is itself a session can be written back to.
            from: message
                .author
                .voice
                .session_id
                .clone()
                .map(|session_id| TalkAddress {
                    machine: message.author.machine.clone(),
                    session_id,
                }),
            text: message.text.clone(),
            // A sender that is not a session is a person on a chat app, and the
            // binding they wrote from is the only way back to them.
            channel: message.author.voice.channel.clone(),
            session_label: Some(snapshot.label.trim())
                .filter(|label| !label.is_empty())
                .map(str::to_string),
            submit,
            require_live_output: false,
        };
        let agy_mid_turn =
            kind == AgentKind::Agy && snapshot.working && deliver == TalkDeliver::Auto;
        let draft_age = (composer == Composer::Occupied)
            .then(|| draft_age_ms(&session, &kind, queued.queued_at))
            .flatten();
        if deliver == TalkDeliver::Now
            || (!agy_mid_turn
                && (queued.due(
                    composer,
                    snapshot.working,
                    snapshot.needs_attention,
                    queued.queued_at,
                ) || stale_draft_due(
                    &queued,
                    composer,
                    snapshot.working,
                    snapshot.needs_attention,
                    draft_age,
                )))
        {
            return Ok(
                match type_message(&session, kind, &queued.body, queued.submit) {
                    Ok(()) => (message, "delivered".into(), None),
                    Err(error) => (message, "failed".into(), Some(format!("{error:#}"))),
                },
            );
        }
        {
            let mut outbox = state
                .outbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if outbox.len() >= OUTBOX_LIMIT {
                bail!(
                    "this machine already holds {OUTBOX_LIMIT} undelivered messages; the sessions \
                     here are not reading them"
                );
            }
            outbox.push(queued);
            state.save_outbox(&outbox);
        }
        spawn_outbox_drainer(state);
        let reason = queued_reason(
            composer,
            snapshot.needs_attention,
            snapshot.attention_reason.as_deref(),
        );
        Ok((message, "queued".into(), Some(reason)))
    }

    /// Hold the prompt a launch carried for its own first message until the
    /// session shows a box ready to take it.
    ///
    /// OpenCode reads a positional argument as the project directory rather
    /// than a prompt and dies on the spot, so the runtime leaves the prompt
    /// out of the command line and sends it here instead. It waits in the same
    /// outbox a queued direct message waits in, and goes in the same way: typed
    /// once the prompt box is there, bounced to whoever started the session if
    /// it never appears. It is not put on the board — this is not one agent
    /// telling another something; it is the prompt the session was started to
    /// work on.
    fn queue_seed_prompt(
        state: &Arc<DaemonState>,
        session_id: &str,
        parent: Option<String>,
        prompt: &str,
    ) {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return;
        }
        let from = parent.map(|session_id| TalkAddress {
            machine: state
                .talk()
                .map(|talk| talk.origin())
                .unwrap_or_else(|_| String::new()),
            session_id,
        });
        let queued = TalkQueued {
            message_id: format!("seed-{session_id}"),
            session_id: session_id.into(),
            body: prompt.into(),
            queued_at: now_ms(),
            deliver: TalkDeliver::Auto,
            from,
            text: prompt.into(),
            // A launch prompt comes from whoever asked for the session, and
            // that is a session or a dashboard, never a chat.
            channel: None,
            session_label: None,
            submit: true,
            require_live_output: false,
        };
        {
            let mut outbox = state
                .outbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if outbox.len() >= OUTBOX_LIMIT {
                eprintln!(
                    "muxloomd could not queue the initial prompt for session {session_id}: the \
                     outbox is full"
                );
                return;
            }
            outbox.push(queued);
            state.save_outbox(&outbox);
        }
        spawn_outbox_drainer(state);
    }

    /// Queue `"continue"` for an Agy session that just failed over from an
    /// exhausted profile onto a healthy one, waiting until the newly spawned
    /// `agy --resume` process has drawn its own live composer.
    fn queue_continue_after_failover(state: &Arc<DaemonState>, session_id: &str) {
        let queued = TalkQueued {
            message_id: format!("continue-{session_id}-{}", now_ms()),
            session_id: session_id.into(),
            body: "continue".into(),
            queued_at: now_ms(),
            deliver: TalkDeliver::Auto,
            from: None,
            text: "continue".into(),
            channel: None,
            session_label: None,
            submit: true,
            require_live_output: true,
        };
        {
            let mut outbox = state
                .outbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            outbox.retain(|existing| {
                !(existing.session_id == session_id && existing.message_id.starts_with("continue-"))
            });
            if outbox.len() >= OUTBOX_LIMIT {
                eprintln!(
                    "muxloomd could not queue continue after failover for session {session_id}: \
                     the outbox is full"
                );
                return;
            }
            outbox.push(queued);
            state.save_outbox(&outbox);
        }
        spawn_outbox_drainer(state);
    }

    /// Refuse a sender that just reached this session.
    ///
    /// The key is the sender rather than its machine: two agents on one
    /// machine are two voices, and one of them being noisy is no reason to
    /// silence the other.
    fn rate_limit_direct(state: &DaemonState, draft: &TalkDraft, session_id: &str) -> Result<()> {
        let sender = format!(
            "{}/{} -> {session_id}",
            draft.author.machine,
            draft.author.voice.session_id.as_deref().unwrap_or("-")
        );
        let now = now_ms();
        let mut directs = state
            .directs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(last) = directs.get(&sender) {
            let waited = now.saturating_sub(*last);
            if waited < DIRECT_INTERVAL_MS {
                bail!(
                    "you sent this session a message {}s ago: wait {}s, or say the rest of it in \
                     one message — every one of them interrupts whatever it is doing",
                    waited / 1000,
                    (DIRECT_INTERVAL_MS - waited).div_ceil(1000)
                );
            }
        }
        // Nothing here is worth remembering once it can no longer refuse
        // anything, and a daemon that runs for weeks would otherwise hold a
        // row per pair forever.
        directs.retain(|_, last| now.saturating_sub(*last) < DIRECT_INTERVAL_MS * 60);
        directs.insert(sender, now);
        Ok(())
    }

    /// The exact bytes a delivered message is typed with, per runtime.
    ///
    /// Codex and Claude Code both understand bracketed paste, which is what
    /// gets a multi-line envelope into the prompt whole; typed as bytes, every
    /// newline in it would submit what came before. The other runtimes are not
    /// known to, so they are told the same thing folded onto one line — and it
    /// ends in a plain `\r`: the Enter keystroke is what OpenCode and pi bind
    /// their submit to. Anything else (a `\n`, an escape sequence) would type
    /// the draft in and leave it sitting in the box, which is what the
    /// "message never got through" reports were.
    /// Settle pause between the end of a bracketed paste (`\x1b[201~`) and the
    /// submitting carriage return (`\r`). Ink (Claude Code), BubbleTea v2
    /// (`agy`), and Ratatui (Codex) can absorb a `\r` that arrives in the same
    /// `read()` chunk as `\x1b[201~`, leaving the message sitting unsubmitted
    /// in the input box.
    const PASTE_SUBMIT_SETTLE: Duration = Duration::from_millis(60);

    fn message_bytes(kind: AgentKind, body: &str, submit: bool) -> Vec<u8> {
        if kind.brackets_paste() {
            paste_bytes(body, submit)
        } else {
            let mut folded = folded(body).into_bytes();
            if submit {
                folded.push(b'\r');
            }
            folded
        }
    }

    /// Type a rendered message into a session as one submission. When
    /// `submit` is true on a bracketed-paste runtime, paste and Enter are sent
    /// in two writes separated by a short settle pause so the composer commits
    /// the paste before receiving Enter.
    fn type_message(
        session: &ManagedSession,
        kind: AgentKind,
        body: &str,
        submit: bool,
    ) -> Result<()> {
        if kind.brackets_paste() && submit {
            session.write_input(&paste_bytes(body, false))?;
            thread::sleep(PASTE_SUBMIT_SETTLE);
            session.write_input(b"\r")
        } else {
            session.write_input(&message_bytes(kind, body, submit))
        }
    }

    /// How long this session's composer-box text has gone without changing,
    /// read on this pass: the first sighting of a draft is age zero, and an
    /// unchanged draft ages up one poll per pass. `None` when there is no box
    /// text to read (an absent or empty composer is the patience constants' to
    /// wait on, not the draft's).
    fn draft_age_ms(session: &ManagedSession, kind: &AgentKind, now: u64) -> Option<u64> {
        let visible_screen = session.visible_screen();
        let draft = composer_text(*kind, &visible_screen)?;
        let mut watch = session
            .draft_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match watch.as_ref() {
            Some((last, changed_at)) if *last == draft => Some(now.saturating_sub(*changed_at)),
            _ => {
                *watch = Some((draft, now));
                Some(0)
            }
        }
    }

    /// What to tell a sender whose message [`TalkQueued::due`] has just held
    /// back, in terms of what they can do about it.
    ///
    /// A session sitting on a question is the case worth saying out loud, and
    /// the one an empty prompt used to be lumped in with. `due` will not type
    /// into a dialog for as long as one is up, so such a message is not waiting
    /// on a turn to end or on a draft to clear — it is waiting on a person.
    /// Saying it goes in "as soon as a prompt appears" reads as a promise that
    /// waiting will fix it, and waiting fixes nothing: the message sits for the
    /// full `DELIVER_EXPIRY_MS` and then comes back undelivered. Name the
    /// question instead, so whoever sent this knows there is something for them
    /// to go and answer.
    ///
    /// An empty prompt otherwise only queues for a `when_idle` sender, who
    /// asked for exactly this.
    fn queued_reason(composer: Composer, attention: bool, question: Option<&str>) -> String {
        match (composer, attention) {
            // A ready prompt is delivered into whether or not a question is up,
            // so reaching here with one means a `when_idle` sender mid-turn.
            (Composer::Ready, _) => {
                "that session is mid-turn; the message goes in when it finishes".to_string()
            }
            (_, true) => {
                let question = question
                    .map(|question| format!(" ({question})"))
                    .unwrap_or_default();
                format!(
                    "that session is waiting on a question{question}, and whatever is typed there \
                     next answers it — so this is held rather than sent, and no amount of waiting \
                     will release it. Answer the question on that session and the message \
                     follows; leave it and this comes back undelivered."
                )
            }
            (Composer::Occupied, false) => {
                "that session's prompt already holds something unsent, and this would be submitted \
                 together with it; it goes in as soon as the prompt clears, or in a few minutes \
                 anyway"
                    .to_string()
            }
            (Composer::Absent, false) => {
                "that session is not showing a prompt to type into — it is starting up, or no \
                 longer running its agent; the message goes in as soon as one appears"
                    .to_string()
            }
        }
    }

    /// Whether a queued message should go in now although [`TalkQueued::due`]
    /// still holds it: the unsent draft it would land behind has gone quiet
    /// (nobody has changed it in `DELIVER_STALE_DRAFT_MS`), or the session has
    /// gone idle and can read it. A `now` delivery never waits on a draft.
    fn stale_draft_due(
        queued: &TalkQueued,
        composer: Composer,
        working: bool,
        attention: bool,
        draft_age: Option<u64>,
    ) -> bool {
        if queued.deliver == TalkDeliver::Now {
            return true;
        }
        if composer != Composer::Occupied || attention || queued.deliver == TalkDeliver::WhenIdle {
            return false;
        }
        !working || draft_age.is_some_and(|age| age >= DELIVER_STALE_DRAFT_MS)
    }

    /// Deliver what the outbox holds to the sessions that have become free
    /// enough to read it, and drop what has waited too long to be worth
    /// delivering at all.
    fn drain_outbox(state: &DaemonState) {
        if state.pending.load(Ordering::Relaxed) == 0 {
            return;
        }
        // The session map is taken first and let go of again: the outbox lock
        // is held while messages are picked, and a lock over both in one order
        // here and the other in `deliver_direct` is how a daemon stops.
        let sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let now = now_ms();
        let mut due = Vec::new();
        let mut lost = Vec::new();
        {
            let mut outbox = state
                .outbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let before = outbox.len();
            outbox.retain(|queued| {
                let Some(session) = sessions.get(&queued.session_id) else {
                    lost.push((queued.clone(), TalkUndelivered::Gone));
                    return false;
                };
                let snapshot = session.snapshot();
                let kind = snapshot.kind.parse::<AgentKind>().ok();
                let Some(kind) = kind.filter(|_| !snapshot.dead && !snapshot.archived) else {
                    lost.push((queued.clone(), TalkUndelivered::Ended));
                    return false;
                };
                if queued.require_live_output
                    && !session.live_composer_ready.load(Ordering::Acquire)
                {
                    if queued.expired(now) {
                        lost.push((queued.clone(), TalkUndelivered::NoPrompt));
                        return false;
                    }
                    return true;
                }
                let composer = snapshot.composer.unwrap_or(Composer::Ready);
                let agy_mid_turn = kind == AgentKind::Agy
                    && snapshot.working
                    && queued.deliver == TalkDeliver::Auto;
                if !agy_mid_turn
                    && queued.due(composer, snapshot.working, snapshot.needs_attention, now)
                {
                    due.push((Arc::clone(session), kind, queued.clone()));
                    return false;
                }
                // A draft that has gone quiet is no reason to keep holding:
                // nobody is finishing it, and a message waiting behind it is
                // stranger than one delivered.
                let draft_age = (composer == Composer::Occupied)
                    .then(|| draft_age_ms(session, &kind, now))
                    .flatten();
                if !agy_mid_turn
                    && stale_draft_due(
                        queued,
                        composer,
                        snapshot.working,
                        snapshot.needs_attention,
                        draft_age,
                    )
                {
                    due.push((Arc::clone(session), kind, queued.clone()));
                    return false;
                }
                if queued.expired(now) {
                    lost.push((queued.clone(), TalkUndelivered::NoPrompt));
                    return false;
                }
                true
            });
            if outbox.len() != before {
                state.save_outbox(&outbox);
            }
        }
        // Outside the lock: writing to a session reaches its keeper, and the
        // queue must never be held across that.
        for (session, kind, queued) in due {
            if let Err(error) = type_message(&session, kind, &queued.body, queued.submit) {
                lost.push((queued, TalkUndelivered::Failed(format!("{error:#}"))));
            }
        }
        for (queued, why) in lost {
            bounce(state, &queued, &why);
        }
    }

    /// Tell the sender that a message never arrived.
    ///
    /// This is the only end an undelivered message has that the sender can act
    /// on. A line on stderr is kept too, because the person running the daemon
    /// is entitled to see it, but the line that matters goes on the board.
    fn bounce(state: &DaemonState, queued: &TalkQueued, why: &TalkUndelivered) {
        eprintln!(
            "muxloomd could not deliver message {} to session {}: {}",
            queued.message_id,
            queued.session_id,
            why.reason()
        );
        let Some(from) = queued.from.clone() else {
            // No session to write back to. A person who sent this from a chat
            // app is still waiting on it, and the board is not somewhere they
            // read — so the chat, or nowhere.
            bounce_to_channel(state, queued, why);
            return;
        };
        let posted = state.talk().and_then(|talk| {
            talk.post(TalkDraft {
                // The bounce belongs to the machine that failed to deliver it,
                // and the sender reads it as a direct wherever they are.
                scope: TalkScope::Machine {
                    machine: String::new(),
                },
                author: TalkAuthor {
                    machine: String::new(),
                    machine_label: String::new(),
                    // Not a session and not a person: muxloom itself, saying
                    // what happened to something it was handed.
                    voice: TalkVoice {
                        session_id: None,
                        label: Some("muxloom".into()),
                        kind: None,
                        human: false,
                        channel: None,
                        channel_quote: None,
                    },
                },
                kind: TalkKind::Direct,
                to: Some(from),
                // The id is what lets a sender's wait end on this rather than
                // on the next thing anyone says.
                reply_to: Some(queued.message_id.clone()),
                text: render_bounce(queued, why),
            })
        });
        if let Err(error) = posted {
            eprintln!(
                "muxloomd could not tell the sender of {} that it never arrived: {error:#}",
                queued.message_id
            );
        }
    }

    /// Tell a person on a chat app that what they sent from it never landed.
    ///
    /// This machine dials the chat itself, out of the bindings a controller
    /// sank down, for the same reason `send_channel_message` does: the message
    /// failed here, and a machine nobody is watching is exactly the machine a
    /// person is most likely to be left waiting on. Proxy settings come from
    /// this daemon's own environment — it has no config of its own to read one
    /// out of, and it was started from a shell that had whatever the machine
    /// uses to reach the outside.
    ///
    /// On its own thread: a chat API is a network round trip with a minute of
    /// timeout behind it, and the outbox drain that called this has other
    /// sessions' messages to deliver.
    fn bounce_to_channel(state: &DaemonState, queued: &TalkQueued, why: &TalkUndelivered) {
        let Some(channel) = queued.channel.clone() else {
            return;
        };
        let set = state
            .channels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let binding = match set.pick(Some(&channel)) {
            Ok(binding) => binding.clone(),
            Err(error) => {
                eprintln!(
                    "muxloomd could not tell the person who sent {} that it never arrived: \
                     {error:#}",
                    queued.message_id
                );
                return;
            }
        };
        let machine = state.talk().map(|talk| talk.label()).unwrap_or_default();
        let message = crate::channel::Outgoing {
            title: "Message not delivered".into(),
            text: crate::talk::render_channel_bounce(queued, why),
            // Not an agent speaking. Saying so is the difference between a
            // person reading this as muxloom's own bookkeeping and reading it
            // as the agent they wrote to finally answering.
            signature: [String::from("muxloom"), machine]
                .into_iter()
                .filter(|part| !part.trim().is_empty())
                .collect::<Vec<_>>()
                .join(" · "),
            ..crate::channel::Outgoing::default()
        };
        let message_id = queued.message_id.clone();
        thread::spawn(move || {
            // Bad news that is itself swallowed leaves the person waiting on an
            // answer to a message nobody has, and this log is the only place
            // that would ever say so. WeChat drops a send on a stale
            // conversation token while answering as though it had taken it, so a
            // bounce is one of the sends most likely to go that way: the person
            // has not written to the bot recently, which is the whole reason
            // there is something to bounce.
            match crate::channel::send(&binding, &message, &[]) {
                Ok(sent) if !sent.delivered() => eprintln!(
                    "muxloomd told nobody that {message_id} never arrived: the chat accepted the \
                     notice without a delivery id, which is what a stale conversation token does \
                     to one"
                ),
                Ok(_) => {}
                Err(error) => eprintln!(
                    "muxloomd could not tell the person who sent {message_id} that it never \
                     arrived: {error:#}"
                ),
            }
        });
    }

    /// Keep an eye on the outbox for as long as it holds anything.
    ///
    /// A queued message waits for a session to stop working, and that is not
    /// something anything here can be woken by: the reader thread sees output,
    /// and an agent finishing is precisely the absence of it. So the wait is a
    /// poll — one that exists only while a message is actually waiting.
    fn spawn_outbox_drainer(state: &Arc<DaemonState>) {
        if state.pending.load(Ordering::Relaxed) == 0 {
            return;
        }
        if state.draining_outbox.swap(true, Ordering::AcqRel) {
            return;
        }
        let state = Arc::clone(state);
        thread::spawn(move || {
            while state.pending.load(Ordering::Relaxed) > 0
                && !state.shutdown.load(Ordering::Acquire)
                && !state.draining.load(Ordering::Acquire)
            {
                thread::sleep(OUTBOX_POLL);
                drain_outbox(&state);
            }
            state.draining_outbox.store(false, Ordering::Release);
            // Something may have queued a message between the last look and
            // the flag coming down, and seen a drainer that was already on its
            // way out.
            if state.pending.load(Ordering::Relaxed) > 0
                && !state.shutdown.load(Ordering::Acquire)
                && !state.draining.load(Ordering::Acquire)
            {
                spawn_outbox_drainer(&state);
            }
        });
    }

    /// The messages a previous daemon was still holding. Like the triggers, a
    /// file that cannot be read is not worth refusing to serve over.
    fn load_outbox(path: &Path) -> Vec<TalkQueued> {
        let Ok(text) = fs::read_to_string(path) else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<TalkQueued>>(&text).unwrap_or_else(|error| {
            eprintln!("muxloomd could not read {}: {error}", path.display());
            Vec::new()
        })
    }

    fn write_outbox(path: &Path, queue: &[TalkQueued]) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(queue)?;
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, text)
            .with_context(|| format!("failed to write {}", temporary.display()))?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, path)
            .with_context(|| format!("failed to replace {}", path.display()))?;
        Ok(())
    }

    /// Load what a previous daemon left in the state directory, recovering the
    /// sessions it was killed before it could finish with.
    ///
    /// A daemon that stops without warning — SIGKILL, an OOM kill, a lost
    /// machine — leaves metadata that still claims a live PTY. That claim can
    /// never be honoured: a PTY master does not outlive the process that opened
    /// it, so there is nothing left to re-attach to. What does survive is the
    /// record and the log beside it, so each interrupted session is retired
    /// into the archive with its history intact. Dropping them, which is what
    /// this did before, lost every running agent of a killed daemon: the
    /// sessions did not come back and could not even be reached in the archive.
    fn recover_persisted_sessions(paths: &DaemonPaths) -> HashMap<String, Arc<PersistedSession>> {
        let mut sessions = HashMap::new();
        match fs::read_dir(&paths.sessions) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|value| value.to_str()) != Some("json")
                        || !entry.file_type().is_ok_and(|kind| kind.is_file())
                    {
                        continue;
                    }
                    // A session whose keeper socket is still on disk is not a
                    // leftover to retire: adoption decides whether it is alive.
                    if path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .is_some_and(|id| keeper::socket_path_for(&paths.keepers, id).exists())
                    {
                        continue;
                    }
                    match load_persisted_session(paths, &path) {
                        Ok(Some((id, session))) => {
                            sessions.insert(id, session);
                        }
                        Ok(None) => {}
                        Err(error) => eprintln!(
                            "muxloomd ignored persisted session {}: {error:#}",
                            path.display()
                        ),
                    }
                }
            }
            Err(error) => eprintln!(
                "muxloomd could not read persisted sessions {}: {error}",
                paths.sessions.display()
            ),
        }
        adopt_orphaned_histories(paths, &mut sessions);
        sessions
    }

    /// Read one session's metadata back, repairing what an interrupted daemon
    /// left behind. `Ok(None)` means the record was discarded rather than
    /// loaded, which only a stale temporary session is.
    fn load_persisted_session(
        paths: &DaemonPaths,
        path: &Path,
    ) -> Result<Option<(String, Arc<PersistedSession>)>> {
        let mut metadata: DaemonSession = serde_json::from_slice(&fs::read(path)?)?;
        validate_session_id(&metadata.id)?;
        if path.file_stem().and_then(|value| value.to_str()) != Some(metadata.id.as_str()) {
            bail!(
                "metadata filename does not match session id {}",
                metadata.id
            );
        }
        let history_path = paths.history.join(format!("{}.ansi", metadata.id));
        if metadata.temporary {
            let _ = fs::remove_file(&history_path);
            let _ = fs::remove_file(path);
            remove_scratch_dir(paths, &metadata.id);
            eprintln!("muxloomd discarded stale temporary session {}", metadata.id);
            return Ok(None);
        }
        if !history_path.exists() {
            // A delete removes the log before the metadata, so a daemon killed
            // between the two leaves a record with nothing to read. Give it an
            // empty log rather than dropping the record: a history directory
            // that is missing for some other reason must not be read as an
            // instruction to erase every session in it.
            if let Err(error) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&history_path)
            {
                eprintln!(
                    "muxloomd could not restore the history of session {}: {error}",
                    metadata.id
                );
            } else {
                eprintln!(
                    "muxloomd loaded session {} without the history it recorded",
                    metadata.id
                );
            }
        }
        let interrupted = !metadata.dead && !metadata.archived;
        if interrupted {
            recover_interrupted_session(&mut metadata, &history_path);
        }
        metadata.dead = true;
        metadata.pid = None;
        metadata.working = false;
        metadata.needs_attention = false;
        metadata.attention_reason = None;
        if interrupted && let Err(error) = persist_session_metadata(path, &metadata) {
            eprintln!(
                "muxloomd could not record the recovery of session {}: {error:#}",
                metadata.id
            );
        }
        let id = metadata.id.clone();
        Ok(Some((
            id,
            Arc::new(PersistedSession {
                metadata: Mutex::new(metadata),
                history_path,
                metadata_path: path.to_path_buf(),
                discarded: Mutex::new(false),
                line_count: OnceLock::new(),
                columns: 80,
                rows: 24,
            }),
        )))
    }

    /// Retire a session whose daemon was killed before it could record how the
    /// session ended.
    ///
    /// The PTY is gone with the daemon that owned it, so recovery here means
    /// recovering the record: the recap the interrupted daemon never wrote is
    /// rebuilt from the tail of the log, and a note is appended so the archived
    /// transcript says why it stops where it does.
    fn recover_interrupted_session(metadata: &mut DaemonSession, history_path: &Path) {
        let orphan = metadata.pid.filter(|pid| process_alive(*pid));
        // Retired, and recorded as retired: the note below tells whoever
        // reads the transcript that this session was archived, and the flag
        // has to agree with it. When it did not, the record was left claiming
        // to be a session nobody had put down - and with no hour on it, so
        // the folder it sits in ordered it by when it *began*, burying a
        // conversation the daemon ended this morning under everything started
        // since. This is the only account of when it stopped that anyone has:
        // the daemon that would have written one is what went away.
        metadata.archived = true;
        metadata.archived_at.get_or_insert_with(now_secs);
        if metadata.recap.is_none()
            && let Ok(kind) = metadata.kind.parse::<AgentKind>()
            && let Some(tail) = history_tail(history_path, RECENT_OUTPUT_LIMIT as u64)
        {
            metadata.recap = extract_recap(kind, &String::from_utf8_lossy(&tail));
        }
        let note = match orphan {
            Some(pid) => format!(
                "\r\n[muxloom] muxloomd stopped unexpectedly; this session was archived. \
                 Its process {pid} outlived the daemon and can no longer be reached.\r\n"
            ),
            None => "\r\n[muxloom] muxloomd stopped unexpectedly; this session was archived.\r\n"
                .to_string(),
        };
        if let Err(error) = append_history_note(history_path, note.as_bytes()) {
            eprintln!(
                "muxloomd could not note the interruption of session {}: {error:#}",
                metadata.id
            );
        }
        eprintln!(
            "muxloomd recovered interrupted session {} into the archive{}",
            metadata.id,
            match orphan {
                Some(pid) => format!("; its process {pid} is still running unattached"),
                None => String::new(),
            }
        );
    }

    /// The size a stopped session's capture is cut back to once it has passed
    /// [`CAPTURE_MAX_BYTES`].
    ///
    /// Nothing has ever taken output out of a capture, so one was bounded only
    /// by the disk. On the machine this was written for they had reached four
    /// point nine gigabytes between them and six hundred megabytes in the
    /// largest, and almost none of that was output anyone would read: an agent
    /// that spins a title bar writes the same escape sequence a hundred
    /// thousand times.
    const CAPTURE_KEEP_BYTES: u64 = 64 * 1024 * 1024;

    /// The size at which a stopped capture is cut back. Well above what is
    /// kept, so a capture sitting near the line is not rewritten every pass.
    const CAPTURE_MAX_BYTES: u64 = 192 * 1024 * 1024;

    /// Drop the oldest output from captures that have outgrown the ceiling.
    ///
    /// Only from captures nobody is writing to. A keeper holds its log open
    /// and appending, and it is the one process here that is never updated —
    /// it outlives daemon generations by design, so it cannot be asked to
    /// reopen a file that was replaced underneath it, and replacing one anyway
    /// would leave it appending to an inode with no name and the session's
    /// output going nowhere. A socket on disk is what says a keeper owns a
    /// session, the same thing adoption reads, so a capture with one is left
    /// alone until the session it belongs to has stopped.
    fn trim_stopped_captures(paths: &DaemonPaths) {
        let Ok(entries) = fs::read_dir(&paths.history) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("ansi")
                || !entry
                    .metadata()
                    .is_ok_and(|file| file.is_file() && file.len() > CAPTURE_MAX_BYTES)
            {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            if keeper::socket_path_for(&paths.keepers, id).exists() {
                continue;
            }
            match trim_capture(&path, CAPTURE_KEEP_BYTES) {
                Ok(0) => {}
                Ok(dropped) => eprintln!(
                    "muxloomd dropped {dropped} bytes of the oldest output in {}",
                    path.display()
                ),
                Err(error) => {
                    eprintln!("muxloomd could not trim {}: {error:#}", path.display())
                }
            }
        }
    }

    /// Rewrite a capture keeping only its newest `keep` bytes, and say how many
    /// went.
    ///
    /// The cut is moved forward to the first line boundary inside what is kept,
    /// so a replay never begins halfway through an escape sequence — one that
    /// does paints the rest of the sequence across the screen as text. A kept
    /// part holding no boundary at all is one enormous line, which is what a
    /// session that paints its screen rather than ending its lines writes;
    /// there is nothing to cut on, so it is kept as it stands.
    fn trim_capture(path: &Path, keep: u64) -> Result<u64> {
        let mut file = File::open(path)
            .with_context(|| format!("failed to open capture {}", path.display()))?;
        let size = file.seek(SeekFrom::End(0))?;
        if size <= keep {
            return Ok(0);
        }
        file.seek(SeekFrom::Start(size - keep))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        let cut = tail
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(0, |boundary| boundary + 1);
        let kept = &tail[cut..];
        // Written beside the capture and renamed over it, so a reader holding
        // the old one reads all of it rather than watching it change underfoot.
        let writing = path.with_extension("ansi.trimming");
        fs::write(&writing, kept)
            .with_context(|| format!("failed to write {}", writing.display()))?;
        fs::rename(&writing, path)
            .with_context(|| format!("failed to rename into {}", path.display()))?;
        Ok(size - kept.len() as u64)
    }

    /// Rebuild records for logs whose metadata did not survive.
    ///
    /// The log is the session; the JSON beside it only describes it. Metadata
    /// that a power cut truncated, or that never reached the disk at all, used
    /// to leave a complete transcript unreachable forever. The session id still
    /// carries the kind and the creation time, which is enough to archive the
    /// log so it stays readable and searchable.
    fn adopt_orphaned_histories(
        paths: &DaemonPaths,
        sessions: &mut HashMap<String, Arc<PersistedSession>>,
    ) {
        let Ok(entries) = fs::read_dir(&paths.history) else {
            return;
        };
        for entry in entries.flatten() {
            let history_path = entry.path();
            if history_path.extension().and_then(|value| value.to_str()) != Some("ansi")
                || !entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                continue;
            }
            let Some(id) = history_path
                .file_stem()
                .and_then(|value| value.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            if sessions.contains_key(&id) || validate_session_id(&id).is_err() {
                continue;
            }
            // A log whose keeper socket is still on disk belongs to a session
            // adoption will handle; archiving it here would bury a live one.
            if keeper::socket_path_for(&paths.keepers, &id).exists() {
                continue;
            }
            let metadata_path = paths.sessions.join(format!("{id}.json"));
            if is_temporary_session_id(&id) {
                // A temporary session leaves no transcript behind by design.
                let _ = fs::remove_file(&history_path);
                let _ = fs::remove_file(&metadata_path);
                continue;
            }
            let Some((kind, created_at, _)) = session_origin_from_id(&id) else {
                eprintln!(
                    "muxloomd left an unrecognized session log in place: {}",
                    history_path.display()
                );
                continue;
            };
            let recap = history_tail(&history_path, RECENT_OUTPUT_LIMIT as u64)
                .and_then(|tail| extract_recap(kind, &String::from_utf8_lossy(&tail)));
            let metadata = DaemonSession {
                id: id.clone(),
                kind: kind.as_str().into(),
                // The working directory lived only in the lost metadata. Home
                // keeps the record listable; a resume asks for a folder anyway.
                path: "~".into(),
                label: "recovered session".into(),
                temporary: false,
                created_at,
                // The record is being written the moment the session is found
                // gone, which is the only account of when it stopped that
                // survived the metadata going missing.
                archived_at: Some(now_secs()),
                pid: None,
                dead: true,
                archived: true,
                recap,
                // Nothing is left to say who the session was talking to, or
                // who started it: the metadata that recorded its folder is
                // what went missing.
                title: None,
                thread: None,
                seed: None,
                // The account of what opened this conversation went missing
                // with the metadata; nothing left can say what it was.
                first_prompt: None,
                working: false,
                needs_attention: false,
                attention_reason: None,
                composer: None,
                parent: None,
                powers: None,
                resumed_from: None,
                resumed_to: None,
                used_at: None,
                profile: None,
                profile_auto: false,
                task_root: None,
                role: None,
                parent_machine: None,
            };
            if let Err(error) = persist_session_metadata(&metadata_path, &metadata) {
                eprintln!("muxloomd could not record recovered session {id}: {error:#}");
            }
            eprintln!("muxloomd recovered session log {id} without its metadata");
            sessions.insert(
                id,
                Arc::new(PersistedSession {
                    metadata: Mutex::new(metadata),
                    history_path,
                    metadata_path,
                    discarded: Mutex::new(false),
                    line_count: OnceLock::new(),
                    columns: 80,
                    rows: 24,
                }),
            );
        }
    }

    /// What a session id still says about the session once its metadata is
    /// gone: the agent that ran, when the controller created it, and whether
    /// it was a temporary one. The shape a launch writes is
    /// `muxloomd-[temporal-]<kind>-<epoch>-<pid>-<sequence>`, so the marker
    /// sits between the prefix and the kind.
    fn session_origin_from_id(session_id: &str) -> Option<(AgentKind, u64, bool)> {
        let rest = session_id.strip_prefix(DAEMON_SESSION_PREFIX)?;
        let temporary = is_temporary_session_id(session_id);
        let rest = if temporary {
            rest.strip_prefix(TEMPORARY_SESSION_MARKER)?
        } else {
            rest
        };
        let mut fields = rest.splitn(3, '-');
        let kind = fields.next()?.parse::<AgentKind>().ok()?;
        let created_at = fields.next().and_then(|value| value.parse().ok())?;
        Some((kind, created_at, temporary))
    }

    /// Whether `pid` still names a live process.
    ///
    /// A child normally goes with the daemon that owned it: closing the last
    /// descriptor of its PTY master hangs the terminal up and the foreground
    /// group is sent SIGHUP. One that ignores the hangup outlives it, but
    /// unreachably — nothing can re-open a master another process created. So
    /// this only reports; it never signals. After a reboot the recorded number
    /// is as likely to belong to a stranger as to the agent that ran.
    fn process_alive(pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        let result = unsafe { libc::kill(pid, 0) };
        result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    /// Whether the process has a child: for a shell, whether it is running
    /// something rather than sitting at its prompt.
    ///
    /// A plain terminal paints no spinner and no interrupt hint, so its screen
    /// cannot say whether anything is happening in it, and a job that writes
    /// nothing for a minute — a build linking, a download, a test suite — is
    /// silent in exactly the way a prompt is. The kernel knows: the shell
    /// forked what it is waiting on, and the child is there until it exits.
    /// A job put in the background counts too, which is right for what a
    /// reader wants to know — whether the terminal is doing something.
    fn has_child_process(pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        child_processes(pid)
    }

    #[cfg(target_os = "macos")]
    fn child_processes(pid: i32) -> bool {
        // One entry is enough: the question is whether there are any.
        let mut children = [0 as libc::pid_t; 4];
        let size = i32::try_from(std::mem::size_of_val(&children)).unwrap_or(i32::MAX);
        let found = unsafe { libc::proc_listchildpids(pid, children.as_mut_ptr().cast(), size) };
        found > 0
    }

    #[cfg(not(target_os = "macos"))]
    fn child_processes(pid: i32) -> bool {
        // Linux lists a task's children outright when the kernel was built
        // with CONFIG_PROC_CHILDREN; when it was not, the parent of every
        // process is in its stat line, which is the long way round.
        if let Ok(children) = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) {
            return children.split_whitespace().next().is_some();
        }
        let Ok(entries) = fs::read_dir("/proc") else {
            return false;
        };
        let wanted = pid.to_string();
        entries.flatten().any(|entry| {
            if !entry
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|byte| byte.is_ascii_digit())
            {
                return false;
            }
            let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                return false;
            };
            // `pid (comm) state ppid ...`; the name can hold spaces and
            // parentheses, so the fields start after the last `)`.
            stat.rsplit_once(')')
                .and_then(|(_, fields)| fields.split_whitespace().nth(1))
                .is_some_and(|parent| parent == wanted)
        })
    }

    /// The last `limit` bytes of a session log, which is where an agent leaves
    /// whatever it has to say for itself.
    fn history_tail(path: &Path, limit: u64) -> Option<Vec<u8>> {
        let mut file = File::open(path).ok()?;
        let end = file.seek(SeekFrom::End(0)).ok()?;
        file.seek(SeekFrom::Start(end.saturating_sub(limit))).ok()?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail).ok()?;
        Some(tail)
    }

    fn append_history_note(path: &Path, note: &[u8]) -> Result<()> {
        let mut history = OpenOptions::new().append(true).open(path)?;
        history.write_all(note)?;
        history.flush()?;
        Ok(())
    }

    pub fn serve(paths: &DaemonPaths) -> Result<()> {
        serve_with_mode(paths, KeeperMode::Process)
    }

    /// Test-only serve whose keepers run on threads: `cargo test` must never
    /// exec its own test binary as a keeper.
    #[cfg(test)]
    pub(crate) fn serve_with_in_process_keepers(paths: &DaemonPaths) -> Result<()> {
        serve_with_mode(paths, KeeperMode::InProcess)
    }

    fn serve_with_mode(paths: &DaemonPaths, keeper_mode: KeeperMode) -> Result<()> {
        // Compute the generation stamp (which hashes the running executable
        // once) before acquiring the serving lock or binding the socket, so
        // concurrent clients never see the lock held before the socket exists
        // or the socket bound before the generation file is written.
        let generation = current_generation();
        paths.prepare()?;
        // Settled before anything is looked at, and held until this process
        // ends: everything below reads and rewrites the state directory on the
        // strength of what it found a moment ago.
        let mut serving = match hold_the_serving_lock(paths)? {
            Some(lock) => lock,
            None => bail!("muxloomd is already running"),
        };
        if paths.socket.exists() {
            if UnixStream::connect(&paths.socket).is_ok() {
                bail!("muxloomd is already running");
            }
            // The lock is this process's, so nothing that knows about one is
            // serving; only a daemon from before there was one can be.
            if the_pid_file_still_names_a_daemon(paths) {
                bail!("muxloomd is running but its socket is not accessible");
            }
            fs::remove_file(&paths.socket).with_context(|| {
                format!("failed to remove stale socket {}", paths.socket.display())
            })?;
        }
        let listener = UnixListener::bind(&paths.socket)
            .with_context(|| format!("failed to bind {}", paths.socket.display()))?;
        fs::set_permissions(&paths.socket, fs::Permissions::from_mode(0o600))?;
        fs::write(&paths.pid, format!("{}\n", std::process::id()))?;
        // Only now, with everything the last daemon left behind read and swept
        // up: until this the lock file is still its record, and its record is
        // what says it has gone.
        record_the_serving_daemon(&mut serving);
        fs::write(&paths.generation, format!("{generation}\n"))?;
        // Whatever generation was being asked to make way, it has. The ask is
        // keyed by generation and would be ignored anyway, but leaving it lying
        // around only makes the state directory harder to read.
        forget_handover_ask(paths);
        let _guard = SocketGuard {
            socket: paths.socket.clone(),
            pid: paths.pid.clone(),
        };
        let state = Arc::new(DaemonState::new(paths.clone(), keeper_mode));
        adopt_keeper_sessions(&state);
        // Only now does this generation know which sessions it has, so only now
        // can a leftover scratch folder be told apart from the folder a live
        // temporary session is sitting in.
        sweep_scratch_dirs(&state);
        // And only now is it settled which captures still have a keeper
        // writing to them, which is the whole of what makes one safe to cut.
        trim_stopped_captures(paths);
        // Messages the last generation was still holding for a busy session
        // are this one's to deliver now that it owns the sessions.
        spawn_outbox_drainer(&state);
        // Every session's runtime has been writing an account of itself all
        // along; this generation starts reading them again.
        spawn_native_history_reader(&state);
        // Tell this machine's agents where the control surface is and how the
        // fleet works, so one launched here — or on a remote the user never
        // configures by hand — can drive the sessions around it. Only when
        // this is the machine's own daemon: that entry is shared by every
        // agent here, and a daemon serving a scratch directory would point
        // them all at an empty fleet. Nothing here is worth refusing to
        // serve over.
        match crate::mcp_register::register_for_this_daemon(paths.is_the_machines_own()) {
            Ok(written) if !written.is_empty() => {
                for path in written {
                    eprintln!("muxloomd wrote its agent setup into {}", path.display());
                }
            }
            Ok(_) => {}
            Err(error) => eprintln!("muxloomd could not set up its agents: {error:#}"),
        }
        // Every one of these signals terminates the process by default. The
        // sessions themselves live in their keepers, so a caught signal only
        // has to stop serving; catching it keeps the exit deliberate instead
        // of mid-frame.
        let signalled = Arc::new(AtomicBool::new(false));
        for signal in [
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGHUP,
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGQUIT,
        ] {
            if let Err(error) = signal_hook::flag::register(signal, Arc::clone(&signalled)) {
                eprintln!("muxloomd could not handle signal {signal}: {error}");
            }
        }
        listener.set_nonblocking(true)?;
        let result = (|| -> Result<()> {
            while still_serving(&state, &signalled) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false)?;
                        let state = Arc::clone(&state);
                        thread::spawn(move || {
                            if let Err(error) = serve_client(stream, state) {
                                eprintln!("muxloomd client closed: {error:#}");
                            }
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        wait_for_connection(&listener, ACCEPT_RECHECK)?;
                    }
                    Err(error) => return Err(error).context("muxloomd accept failed"),
                }
            }
            Ok(())
        })();
        // Sessions are not retired here: their keepers own them, keep writing
        // their histories, and hand them to whichever daemon serves next.
        result
    }

    /// How long the accept loop waits on the socket before looking up to see
    /// whether it is still the generation serving this directory. Nobody waits
    /// on this: a connection arriving inside it is handed over as it lands.
    const ACCEPT_RECHECK: Duration = Duration::from_millis(200);

    /// Wait until a connection is pending, or until the timeout passes.
    ///
    /// The listener is non-blocking so the loop can look at [`still_serving`]
    /// between connections, and it used to do that by sleeping twenty
    /// milliseconds at a time. Nothing was waiting on that sleep except every
    /// client: a connection is queued by the kernel the moment it is made, and
    /// then sat in the backlog until the loop next woke, so an agent's request
    /// paid ten milliseconds of it on average before the daemon had looked at
    /// the socket at all — and the surface every agent uses opens a fresh
    /// connection per request.
    ///
    /// Waiting on the socket itself re-checks just as often and costs the
    /// waiting client nothing.
    fn wait_for_connection(listener: &UnixListener, timeout: Duration) -> io::Result<()> {
        let mut watched = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one initialised pollfd, and a count that says so.
        if unsafe { libc::poll(&mut watched, 1, millis) } < 0 {
            let error = io::Error::last_os_error();
            // A signal is what the loop is looking up to notice, so waking for
            // one is the wait doing its job, not failing at it.
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Whether this generation is still serving, latching a signal into the
    /// shutdown flag on the way past.
    ///
    /// The latch is the point. A signal is this generation being retired, and
    /// the session readers decide what a keeper hanging up meant by reading
    /// that flag: with it set the keeper was taken over, without it the keeper
    /// crashed and the session is dead. Ending the accept loop on a signal
    /// alone left it clear, so the readers of a daemon that had been told to
    /// stand down outlived it just long enough to see the next generation adopt
    /// their keepers, call that a crash, and write `dead` over the sessions
    /// that generation had brought back — every session grey right after an
    /// upgrade, with its keeper and its child running the whole time.
    fn still_serving(state: &DaemonState, signalled: &AtomicBool) -> bool {
        if signalled.load(Ordering::Acquire) {
            state.shutdown.store(true, Ordering::Release);
        }
        !state.shutdown.load(Ordering::Acquire)
    }

    /// Held for as long as this process serves the state directory, and given
    /// up by the kernel however the process ends — including the ends that run
    /// no destructor.
    struct ServeLock {
        /// Held open for the life of the daemon, because that is exactly how
        /// long the lock lasts, and written into once the daemon knows it is
        /// the one serving.
        held: File,
    }

    /// Which daemon serves a state directory, decided once by the kernel
    /// rather than by each arrival looking around.
    ///
    /// Looking was a race, and the handover walks straight into it: a client
    /// stops the daemon it is replacing and starts one, and every other client
    /// on the machine is doing the same thing at the same moment. Each finds
    /// nothing listening, each removes the socket it just found stale, and each
    /// binds. The last to bind owns the path; the others hold a listener on an
    /// unlinked inode and accept nothing for the rest of their lives, having
    /// already written their pid over the winner's — and when one of them goes,
    /// its [`SocketGuard`] takes the winner's socket and pid file with it. A
    /// machine could come out of an upgrade with a daemon nobody can reach and
    /// a pid file naming a daemon that is not serving.
    ///
    /// An exclusive lock answers it before anything is looked at. The file is
    /// never removed, so the lock is on one inode for the life of the directory
    /// and cannot be lost by somebody unlinking the thing it is held on.
    ///
    /// Taking the lock does not record who took it: what the file still says
    /// is how the checks below tell a pid file left behind by a daemon that
    /// died from one that still names a daemon, so it is left alone until
    /// those have been made. See [`record_the_serving_daemon`].
    ///
    /// `Ok(None)` means another daemon is already serving here. A filesystem
    /// that cannot lock at all is not a reason to refuse to serve: say so and
    /// go on, which is no worse than every build before this one.
    fn hold_the_serving_lock(paths: &DaemonPaths) -> Result<Option<ServeLock>> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&paths.lock)
            .with_context(|| format!("failed to open {}", paths.lock.display()))?;
        // Everything that only wants to *know* whether a daemon is serving
        // takes this same lock for a moment to find out, so an occupied answer
        // is worth asking for twice: one held for microseconds is a question
        // being asked, and one held by a daemon is held for its whole life.
        let deadline = Instant::now() + Duration::from_millis(300);
        let taken = loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break Ok(());
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                break Err(error);
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(10));
        };
        if let Err(error) = taken {
            eprintln!(
                "muxloomd cannot lock {}, so it is serving without one: {error}",
                paths.lock.display()
            );
            return Ok(Some(ServeLock { held: file }));
        }
        Ok(Some(ServeLock { held: file }))
    }

    /// Write this daemon into the locked file, beside the pid file and saying
    /// the same thing, so that whoever finds the two of them after this daemon
    /// is gone can tell that it is gone. See
    /// [`the_pid_file_still_names_a_daemon`].
    fn record_the_serving_daemon(lock: &mut ServeLock) {
        let _ = lock.held.set_len(0);
        let _ = lock.held.rewind();
        let _ = lock
            .held
            .write_all(format!("{}\n", std::process::id()).as_bytes());
        let _ = lock.held.flush();
    }

    /// Whether a daemon is serving this directory, asked of the kernel rather
    /// than of a number in a file.
    ///
    /// The lock is released the moment the process ends, however it ends, so
    /// this is true exactly while a daemon is there. `kill(pid, 0)` is not:
    /// it is true of a daemon that has exited and not yet been reaped, and
    /// after a reboot it is true of whichever stranger the kernel handed the
    /// number to next. Both made "muxloomd is running but its socket is not
    /// accessible" a wedge nothing could clear on its own.
    fn a_daemon_is_serving(paths: &DaemonPaths) -> bool {
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&paths.lock) else {
            // Nothing that knows about the lock has ever served here, so the
            // number is all there is to go on.
            return daemon_process_alive(paths);
        };
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return true;
        }
        // It came free, so nothing is serving under a lock; a daemon from
        // before there was one still might be.
        the_pid_file_still_names_a_daemon(paths)
    }

    /// Whether the number in the pid file still names the daemon that wrote it.
    ///
    /// Asked only where the lock is known to be free, and it is the record in
    /// the lock file that answers it. A daemon that dies without clearing up —
    /// a `kill -9`, a power cut — leaves its pid file behind, and after a
    /// reboot that number belongs to whoever the kernel handed it to next.
    /// Signalling that stranger was how `stop` reported success and changed
    /// nothing, and treating it as a daemon was how a machine could refuse to
    /// start one forever. The lock file remembers which daemon last held the
    /// lock: a pid file naming that same daemon, with the lock now free, names
    /// somebody who has gone.
    fn the_pid_file_still_names_a_daemon(paths: &DaemonPaths) -> bool {
        if !daemon_process_alive(paths) {
            return false;
        }
        let number = |path: &Path| {
            fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
        };
        match number(&paths.lock) {
            Some(last_to_serve) => number(&paths.pid) != Some(last_to_serve),
            // No record: a daemon from before the lock existed, and the number
            // is all there is to go on.
            None => true,
        }
    }

    struct SocketGuard {
        socket: PathBuf,
        pid: PathBuf,
    }

    impl Drop for SocketGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.socket);
            let _ = fs::remove_file(&self.pid);
        }
    }

    struct ClientGuard(Arc<DaemonState>);

    impl Drop for ClientGuard {
        fn drop(&mut self) {
            self.0.clients.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Counts a request for as long as it is being answered, however it ends.
    struct RequestGuard(Arc<DaemonState>);

    impl Drop for RequestGuard {
        fn drop(&mut self) {
            self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Take a client onto the daemon's books. `None` is this daemon standing
    /// down: the connection belongs to the next generation, not to this one.
    fn register_client(state: &Arc<DaemonState>) -> Option<ClientGuard> {
        let _registration = state
            .client_gate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.draining.load(Ordering::Acquire) {
            return None;
        }
        state.clients.fetch_add(1, Ordering::Relaxed);
        Some(ClientGuard(Arc::clone(state)))
    }

    fn serve_client(mut stream: UnixStream, state: Arc<DaemonState>) -> Result<()> {
        let Some(_client_guard) = register_client(&state) else {
            return Ok(());
        };
        let outbound = stream.try_clone()?;
        // Nothing the daemon writes to a client may wait on that client for
        // ever - see [`CLIENT_WRITE_TIMEOUT`]. The option belongs to the socket
        // rather than to either handle on it, so reads are unaffected.
        outbound.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))?;
        let writer = Arc::new(Mutex::new(outbound));
        let flow = Arc::new(StreamFlow::default());
        let client_id = state.next_subscriber.fetch_add(1, Ordering::Relaxed);
        let client_json_lz4 = Arc::new(AtomicBool::new(false));
        let mut subscriptions: HashMap<u32, ClientStream> = HashMap::new();
        let result = (|| -> Result<()> {
            while let Some(frame) = Frame::read_from(&mut stream)? {
                match frame.kind {
                    FrameKind::Heartbeat => {
                        write_frame(
                            &writer,
                            &Frame::new(FrameKind::Heartbeat, 0, frame.request_id, vec![]),
                        )?;
                    }
                    FrameKind::WindowUpdate => {
                        flow.add(frame.stream_id, frame.window_credit()?);
                    }
                    FrameKind::Request => {
                        let request = match frame.decode_json::<DaemonRequest>() {
                            Ok(request) => request,
                            Err(error) => {
                                write_response(
                                    &writer,
                                    frame.request_id,
                                    &DaemonResponse::Error {
                                        message: error.to_string(),
                                    },
                                )?;
                                continue;
                            }
                        };
                        let writer = Arc::clone(&writer);
                        let state = Arc::clone(&state);
                        let json_lz4 = Arc::clone(&client_json_lz4);
                        state.in_flight.fetch_add(1, Ordering::AcqRel);
                        thread::spawn(move || {
                            let _in_flight = RequestGuard(Arc::clone(&state));
                            if let Err(error) = handle_request_for_client(
                                &writer,
                                &state,
                                client_id,
                                &json_lz4,
                                frame.request_id,
                                request,
                            ) {
                                let _ = write_response(
                                    &writer,
                                    frame.request_id,
                                    &DaemonResponse::Error {
                                        message: error.to_string(),
                                    },
                                );
                            }
                        });
                    }
                    FrameKind::OpenStream => {
                        let decoded = frame.decode_json::<OpenStream>()?;
                        // One failing stream must not tear down the whole
                        // multiplexed connection: every stream on it (other
                        // live terminals, keystrokes, file streams) would be
                        // cut and force a seconds-long re-dial. So each arm
                        // returns a Result and the failures are answered where
                        // the stream failed - a per-stream error reply - while
                        // only the pipe staying healthy (being able to write
                        // that reply at all) is allowed to end the connection.
                        let opened = (|| -> anyhow::Result<()> {
                            match decoded {
                                OpenStream::Pty {
                                    session_id,
                                    columns,
                                    rows,
                                    ..
                                } => {
                                    let session = daemon_session(&state, &session_id)?;
                                    let req_cols = columns.max(20);
                                    let req_rows = rows.max(5);
                                    let has_existing_subscribers = !session
                                        .subscribers
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                                        .is_empty();
                                    let rebuilt = session.screen_rebuilt.load(Ordering::Relaxed);
                                    // Only resize the child PTY on attach when no other
                                    // viewer is currently watching: a passive second
                                    // viewer must not yank or flash the active viewer's
                                    // layout just by opening the tab. Its local parser
                                    // receives the true PTY size via `OSC 1337;MuxloomSize`.
                                    if !has_existing_subscribers {
                                        session.resize(req_cols, req_rows)?;
                                    }
                                    let subscriber_id =
                                        state.next_subscriber.fetch_add(1, Ordering::Relaxed);
                                    let kind = session
                                        .metadata
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                                        .kind
                                        .parse::<AgentKind>()
                                        .ok();
                                    let repaints_on_resize = matches!(
                                        kind,
                                        Some(AgentKind::Codex)
                                            | Some(AgentKind::Claude)
                                            | Some(AgentKind::OpenCode)
                                            | Some(AgentKind::Pi)
                                            | Some(AgentKind::Agy)
                                    );
                                    // When `rebuilt` is set (adopted after a daemon
                                    // upgrade from a bounded history tail), force one
                                    // spaced two-frame SIGWINCH nudge so differential
                                    // TUIs repaint their complete screen. When only the
                                    // size changed above, `session.resize` already sent
                                    // a single real `TIOCSWINSZ` at `(req_cols, req_rows)`.
                                    let force_repaint = repaints_on_resize && rebuilt;
                                    let opened_frame = Frame::json(
                                        FrameKind::OpenStream,
                                        frame.stream_id,
                                        frame.request_id,
                                        &StreamOpened {
                                            initial_window: INITIAL_STREAM_WINDOW,
                                            total_bytes: None,
                                        },
                                    )?;
                                    {
                                        let mut locked_writer = writer.lock().map_err(|_| {
                                            anyhow!("daemon connection writer is poisoned")
                                        })?;
                                        let snapshot = {
                                            let screen = session
                                                .screen
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                                            let snapshot_seq =
                                                session.screen_seq.load(Ordering::Acquire);
                                            let inline = session
                                                .inline
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                                            let title = session
                                                .activity
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                                .title()
                                                .map(str::to_string);
                                            let snapshot = ManagedSession::format_screen_snapshot(
                                                &screen,
                                                &inline,
                                                title.as_deref(),
                                            );
                                            let initial_active_ms = if has_existing_subscribers {
                                                0
                                            } else {
                                                now_ms()
                                            };
                                            session
                                                .subscribers
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                                .insert(
                                                    subscriber_id,
                                                    Subscriber {
                                                        client_id,
                                                        stream_id: frame.stream_id,
                                                        writer: Arc::clone(&writer),
                                                        after_seq: snapshot_seq,
                                                        columns: req_cols,
                                                        rows: req_rows,
                                                        last_active_ms: initial_active_ms,
                                                    },
                                                );
                                            snapshot
                                        };
                                        subscriptions.insert(
                                            frame.stream_id,
                                            ClientStream::Pty {
                                                session: Arc::clone(&session),
                                                subscriber_id,
                                            },
                                        );
                                        opened_frame.write_to(&mut *locked_writer)?;
                                        for chunk in snapshot.chunks(DATA_CHUNK_SIZE) {
                                            Frame::data(frame.stream_id, 0, chunk, true)
                                                .write_to(&mut *locked_writer)?;
                                        }
                                    }
                                    if force_repaint {
                                        let active_cols =
                                            session.columns.load(Ordering::Relaxed).max(20);
                                        let active_rows =
                                            session.rows.load(Ordering::Relaxed).max(5);
                                        let nudge_columns = if active_cols > 20 {
                                            active_cols - 1
                                        } else {
                                            active_cols + 1
                                        };
                                        if let Err(error) = session
                                            .resize(nudge_columns, active_rows)
                                            .and_then(|()| session.resize(active_cols, active_rows))
                                        {
                                            eprintln!(
                                                "muxloomd attach repaint nudge failed for {session_id}: {error:#}"
                                            );
                                        }
                                    }
                                    session.screen_rebuilt.store(false, Ordering::Relaxed);
                                }
                                OpenStream::File {
                                    path,
                                    offset,
                                    length,
                                } => {
                                    open_download_stream(
                                        &writer, &flow, &frame, path, offset, length, true,
                                    )?;
                                }
                                OpenStream::Media {
                                    path,
                                    offset,
                                    length,
                                } => {
                                    open_download_stream(
                                        &writer, &flow, &frame, path, offset, length, false,
                                    )?;
                                }
                                OpenStream::Upload { path, size } => {
                                    let destination = PathBuf::from(path);
                                    let parent = destination
                                        .parent()
                                        .context("upload destination has no parent")?;
                                    if !parent.is_dir() {
                                        bail!("upload destination directory does not exist");
                                    }
                                    let nonce =
                                        state.next_subscriber.fetch_add(1, Ordering::Relaxed);
                                    let temporary_path = parent.join(format!(
                                        ".muxloom-upload-{}-{nonce}",
                                        std::process::id()
                                    ));
                                    let file = OpenOptions::new()
                                        .create_new(true)
                                        .write(true)
                                        .open(&temporary_path)?;
                                    subscriptions.insert(
                                        frame.stream_id,
                                        ClientStream::Upload {
                                            file,
                                            temporary_path,
                                            destination,
                                            remaining: size,
                                        },
                                    );
                                    write_stream_opened(&writer, &frame, Some(size))?;
                                }
                                OpenStream::Tcp { host, port } => {
                                    match connect_forward(host.as_str(), port) {
                                        Ok(socket) => {
                                            socket.set_nodelay(true)?;
                                            let reader = socket.try_clone()?;
                                            subscriptions.insert(
                                                frame.stream_id,
                                                ClientStream::Tcp { socket },
                                            );
                                            write_stream_opened(&writer, &frame, None)?;
                                            flow.open(frame.stream_id);
                                            let writer = Arc::clone(&writer);
                                            let flow = Arc::clone(&flow);
                                            let stream_id = frame.stream_id;
                                            thread::spawn(move || {
                                                if let Err(error) =
                                                    stream_tcp(&writer, &flow, stream_id, reader)
                                                {
                                                    eprintln!(
                                                        "muxloomd TCP stream {stream_id} failed: {error:#}"
                                                    );
                                                }
                                                flow.close(stream_id);
                                            });
                                        }
                                        Err(error) => {
                                            anyhow::bail!(
                                                "cannot connect to {host}:{port}: {error}"
                                            );
                                        }
                                    }
                                }
                            }
                            Ok(())
                        })();
                        if let Err(error) = opened {
                            write_stream_error(&writer, &frame, error.to_string())?;
                        }
                    }
                    FrameKind::Data => {
                        if let Some(stream) = subscriptions.get_mut(&frame.stream_id) {
                            let payload = frame.decoded_payload()?;
                            match stream {
                                ClientStream::Pty {
                                    session,
                                    subscriber_id,
                                } => session.write_subscriber_input(*subscriber_id, &payload)?,
                                ClientStream::Upload {
                                    file, remaining, ..
                                } => {
                                    if payload.len() as u64 > *remaining {
                                        bail!("upload sent more bytes than declared");
                                    }
                                    file.write_all(&payload)?;
                                    *remaining -= payload.len() as u64;
                                }
                                ClientStream::Tcp { socket } => socket.write_all(&payload)?,
                            }
                        }
                    }
                    FrameKind::CloseStream => {
                        if let Some(stream) = subscriptions.remove(&frame.stream_id) {
                            close_client_stream(stream)?;
                        }
                    }
                    FrameKind::Response | FrameKind::Error => {
                        write_response(
                            &writer,
                            frame.request_id,
                            &DaemonResponse::Error {
                                message: format!("unexpected client frame {:?}", frame.kind),
                            },
                        )?;
                    }
                }
            }
            Ok(())
        })();
        for (_, stream) in subscriptions {
            cleanup_client_stream(stream);
        }
        flow.disconnect();
        result
    }

    fn write_stream_opened<W: Write>(
        writer: &Arc<Mutex<W>>,
        frame: &Frame,
        total_bytes: Option<u64>,
    ) -> Result<()> {
        write_frame(
            writer,
            &Frame::json(
                FrameKind::OpenStream,
                frame.stream_id,
                frame.request_id,
                &StreamOpened {
                    initial_window: INITIAL_STREAM_WINDOW,
                    total_bytes,
                },
            )?,
        )
    }

    fn write_stream_error<W: Write>(
        writer: &Arc<Mutex<W>>,
        frame: &Frame,
        message: String,
    ) -> Result<()> {
        write_frame(
            writer,
            &Frame::json(
                FrameKind::Error,
                frame.stream_id,
                frame.request_id,
                &DaemonResponse::Error { message },
            )?,
        )
    }

    fn open_download_stream(
        writer: &Arc<Mutex<UnixStream>>,
        flow: &Arc<StreamFlow>,
        frame: &Frame,
        path: String,
        offset: u64,
        length: Option<u64>,
        compress: bool,
    ) -> Result<()> {
        use std::io::{Seek, SeekFrom};

        let mut file = File::open(&path).with_context(|| format!("failed to open {path}"))?;
        let total = file.metadata()?.len();
        if offset > total {
            bail!("stream offset is past end of file");
        }
        file.seek(SeekFrom::Start(offset))?;
        let remaining = length.unwrap_or(total - offset).min(total - offset);
        write_stream_opened(writer, frame, Some(total))?;
        flow.open(frame.stream_id);
        let writer = Arc::clone(writer);
        let flow = Arc::clone(flow);
        let stream_id = frame.stream_id;
        thread::spawn(move || {
            if let Err(error) = stream_file(&writer, &flow, stream_id, file, remaining, compress) {
                eprintln!("muxloomd file stream failed: {error:#}");
            }
            flow.close(stream_id);
        });
        Ok(())
    }

    fn stream_file(
        writer: &Arc<Mutex<UnixStream>>,
        flow: &StreamFlow,
        stream_id: u32,
        mut file: File,
        mut remaining: u64,
        compress: bool,
    ) -> Result<()> {
        let mut buffer = vec![0; DATA_CHUNK_SIZE];
        while remaining > 0 {
            let capacity = remaining.min(DATA_CHUNK_SIZE as u64) as usize;
            flow.consume(stream_id, capacity)?;
            let read = file.read(&mut buffer[..capacity])?;
            if read == 0 {
                break;
            }
            write_frame(
                writer,
                &Frame::data(stream_id, 0, &buffer[..read], compress),
            )?;
            remaining -= read as u64;
        }
        write_frame(
            writer,
            &Frame::new(FrameKind::CloseStream, stream_id, 0, vec![]),
        )
    }

    fn stream_tcp<W: Write>(
        writer: &Arc<Mutex<W>>,
        flow: &StreamFlow,
        stream_id: u32,
        mut socket: TcpStream,
    ) -> Result<()> {
        let mut buffer = vec![0; DATA_CHUNK_SIZE];
        loop {
            let read = socket.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            flow.consume(stream_id, read)?;
            write_frame(writer, &Frame::data(stream_id, 0, &buffer[..read], false))?;
        }
        write_frame(
            writer,
            &Frame::new(FrameKind::CloseStream, stream_id, 0, vec![]),
        )
    }

    fn close_client_stream(stream: ClientStream) -> Result<()> {
        match stream {
            ClientStream::Pty {
                session,
                subscriber_id,
            } => {
                session.remove_subscriber(subscriber_id);
                Ok(())
            }
            ClientStream::Upload {
                mut file,
                temporary_path,
                destination,
                remaining,
            } => {
                file.flush()?;
                if remaining != 0 {
                    drop(file);
                    let _ = fs::remove_file(&temporary_path);
                    bail!("upload closed with {remaining} bytes missing");
                }
                file.sync_all()?;
                drop(file);
                fs::rename(&temporary_path, &destination).with_context(|| {
                    format!(
                        "failed to activate upload {}",
                        destination.to_string_lossy()
                    )
                })
            }
            ClientStream::Tcp { socket } => {
                let _ = socket.shutdown(Shutdown::Both);
                Ok(())
            }
        }
    }

    fn cleanup_client_stream(stream: ClientStream) {
        match stream {
            ClientStream::Pty {
                session,
                subscriber_id,
            } => {
                session.remove_subscriber(subscriber_id);
            }
            ClientStream::Upload { temporary_path, .. } => {
                let _ = fs::remove_file(temporary_path);
            }
            ClientStream::Tcp { socket } => {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
    }

    #[cfg(test)]
    fn handle_request(
        writer: &Arc<Mutex<UnixStream>>,
        state: &Arc<DaemonState>,
        request_id: u64,
        request: DaemonRequest,
    ) -> Result<()> {
        let json_lz4 = AtomicBool::new(false);
        handle_request_for_client(writer, state, 0, &json_lz4, request_id, request)
    }

    fn handle_request_for_client(
        writer: &Arc<Mutex<UnixStream>>,
        state: &Arc<DaemonState>,
        client_id: u64,
        client_json_lz4: &AtomicBool,
        request_id: u64,
        request: DaemonRequest,
    ) -> Result<()> {
        let write_response =
            |writer: &Arc<Mutex<UnixStream>>, request_id: u64, response: &DaemonResponse| {
                let compress = !matches!(response, DaemonResponse::Hello { .. })
                    && client_json_lz4.load(Ordering::Acquire);
                write_response_compressed(writer, request_id, response, compress)
            };
        match request {
            DaemonRequest::Hello {
                protocol_version,
                capabilities,
                ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return write_response(
                        writer,
                        request_id,
                        &DaemonResponse::Error {
                            message: format!(
                                "protocol mismatch: client={protocol_version} daemon={PROTOCOL_VERSION}"
                            ),
                        },
                    );
                }
                if capabilities.iter().any(|cap| cap == JSON_LZ4_CAPABILITY) {
                    client_json_lz4.store(true, Ordering::Release);
                }
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Hello {
                        daemon_version: env!("CARGO_PKG_VERSION").into(),
                        protocol_version: PROTOCOL_VERSION,
                        pid: std::process::id(),
                        daemon_generation: current_generation(),
                        capabilities: vec![
                            "multiplex-v1".into(),
                            "compression-lz4-v1".into(),
                            JSON_LZ4_CAPABILITY.into(),
                            "shell-compat-v1".into(),
                            "pty-v1".into(),
                            "send-input-v1".into(),
                            "files-v1".into(),
                            "history-v1".into(),
                            "media-v1".into(),
                            FORWARD_CAPABILITY.into(),
                            LISTENERS_CAPABILITY.into(),
                            MULTI_ATTACH_CAPABILITY.into(),
                            "handover-drain-v1".into(),
                            "triggers-v1".into(),
                            TALK_CAPABILITY.into(),
                            crate::profiles::CAPABILITY.into(),
                            crate::profiles::RENAME_CAPABILITY.into(),
                            crate::profiles::USAGE_REFRESH_CAPABILITY.into(),
                            crate::profiles::AUTO_SUBAGENTS_CAPABILITY.into(),
                            DIRECT_CAPABILITY.into(),
                            RELAY_CAPABILITY.into(),
                            CHANNELS_CAPABILITY.into(),
                            PARENT_ALERT_CAPABILITY.into(),
                            LINEAGE_CAPABILITY.into(),
                            HISTORY_SEARCH_CAPABILITY.into(),
                            THREADS_CAPABILITY.into(),
                            OPENCODE_THREADS_CAPABILITY.into(),
                        ],
                    },
                )
            }
            DaemonRequest::Ping => write_response(
                writer,
                request_id,
                &DaemonResponse::Pong {
                    unix_time_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64,
                },
            ),
            DaemonRequest::Status => write_response(
                writer,
                request_id,
                &DaemonResponse::Status {
                    pid: std::process::id(),
                    uptime_ms: state
                        .started
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64,
                    clients: state.clients.load(Ordering::Relaxed),
                },
            ),
            DaemonRequest::PrepareHandover => {
                let ready = prepare_handover(state);
                let delivered = write_response(
                    writer,
                    request_id,
                    if ready {
                        &DaemonResponse::HandoverReady
                    } else {
                        &DaemonResponse::HandoverDeferred
                    },
                );
                // Draining is the promise this daemon cannot take back: it has
                // already stopped accepting work. Keep it even when the client
                // that asked hung up before the answer reached it, because a
                // daemon left alive and draining answers every later launch
                // with a refusal, and its callers spend the rest of its life
                // on the compatibility fallback.
                if ready {
                    state.shutdown.store(true, Ordering::Release);
                }
                delivered
            }
            DaemonRequest::ProbeExecutables { executables } => {
                let available = executables
                    .into_iter()
                    .filter(|executable| executable_available(executable))
                    .collect();
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Executables { available },
                )
            }
            DaemonRequest::ListTcpListeners => write_response(
                writer,
                request_id,
                &DaemonResponse::TcpListeners {
                    ports: tcp_listener_ports()?,
                },
            ),
            DaemonRequest::ListSessions { live_only, only } => {
                // Which sessions there are is taken under the lock; what each
                // of them is doing is worked out after letting it go. Reading a
                // session means drawing its screen and running the classifiers
                // over it, and the map this holds is the one every other thing
                // the daemon does has to go through to find a session at all -
                // typing into one, opening its screen, handing it a message. A
                // dashboard asking three times a second is not a reason for
                // those to queue behind a room-full of screens being drawn.
                //
                // Asked about one session, the lookup is the same one and the
                // reading is the part that stops happening: a round about a
                // single id used to draw every screen on the machine to keep
                // one of them.
                let live = {
                    let guard = state
                        .sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match &only {
                        Some(id) => guard
                            .get(id)
                            .map(Arc::clone)
                            .into_iter()
                            .collect::<Vec<_>>(),
                        None => guard.values().map(Arc::clone).collect::<Vec<_>>(),
                    }
                };
                let mut sessions: Vec<_> = live
                    .iter()
                    .map(|session| {
                        // This pass of classification is also where a waiting
                        // child gets marked for its parent: whoever is asking —
                        // dashboard, MCP client, or controller round — runs the
                        // same edge check, and the edge waits for whichever
                        // controller comes round to collect it.
                        let snapshot = session.snapshot();
                        session.note_parent_alert(&snapshot);
                        snapshot
                    })
                    .collect();
                // The archive this daemon read at startup. A caller watching
                // what is running does not want it: no session in there can
                // change while the daemon runs, and there is one for every
                // conversation the machine has ever held.
                if !live_only {
                    let guard = state
                        .persisted_sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match &only {
                        // A session is in one list or the other, so an id
                        // already answered for is not looked for again.
                        Some(id) if sessions.is_empty() => {
                            sessions.extend(guard.get(id).map(|session| session.snapshot()));
                        }
                        Some(_) => {}
                        None => sessions.extend(guard.values().map(|session| session.snapshot())),
                    }
                }
                write_response(writer, request_id, &DaemonResponse::Sessions { sessions })
            }
            DaemonRequest::Lineage => {
                // Read straight off the metadata under each lock: no screen is
                // drawn and no recap is classified, because a parent link
                // cannot be read off a screen. Both maps, because the chain
                // from a live session up to the one that started it can pass
                // through an ancestor that has since been put down — leaving
                // the archive out here would refuse messages that are allowed.
                let mut parents: Vec<(String, Option<String>)> = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .values()
                    .map(|session| session.parentage())
                    .collect();
                parents.extend(
                    state
                        .persisted_sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .values()
                        .map(|session| session.parentage()),
                );
                write_response(writer, request_id, &DaemonResponse::Parents { parents })
            }
            DaemonRequest::Launch {
                session_id,
                kind,
                path,
                label,
                temporary,
                executable,
                args,
                environment,
                created_at,
                columns,
                rows,
                parent,
                powers,
                initial_prompt,
                first_prompt,
                profile,
            } => {
                let _drain_guard = state
                    .client_gate
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _launch_guard = state
                    .launch_gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.draining.load(Ordering::Acquire) {
                    bail!("muxloomd is draining for a generation handover");
                }
                let session = launch_session(
                    state,
                    session_id.clone(),
                    kind,
                    path,
                    label,
                    temporary,
                    executable,
                    args,
                    environment,
                    created_at,
                    columns,
                    rows,
                    parent.clone(),
                    powers,
                    first_prompt,
                    profile,
                )?;
                if let Some(prompt) = initial_prompt.as_deref() {
                    let resolved_parent = session
                        .metadata
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .parent
                        .clone();
                    queue_seed_prompt(state, &session_id, resolved_parent, prompt);
                }
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Launched {
                        session: Box::new(session.snapshot()),
                    },
                )
            }
            DaemonRequest::Resize {
                session_id,
                columns,
                rows,
            } => {
                daemon_session(state, &session_id)?.resize_for_client(client_id, columns, rows)?;
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::SendInput { session_id, bytes } => {
                daemon_session(state, &session_id)?.write_input(&bytes)?;
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::SetTrigger { trigger } => {
                let stored = set_trigger(state, trigger)?;
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Triggers {
                        triggers: vec![stored],
                    },
                )
            }
            DaemonRequest::ListTriggers { session_id } => {
                let triggers = state
                    .triggers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .iter()
                    .filter(|armed| {
                        session_id
                            .as_ref()
                            .is_none_or(|wanted| &armed.spec.session_id == wanted)
                    })
                    .map(|armed| armed.spec.clone())
                    .collect();
                write_response(writer, request_id, &DaemonResponse::Triggers { triggers })
            }
            DaemonRequest::DeleteTrigger { id } => {
                {
                    let mut triggers = state
                        .triggers
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let before = triggers.len();
                    triggers.retain(|armed| armed.spec.id != id);
                    if triggers.len() == before {
                        bail!("no trigger {id}");
                    }
                    state.armed.store(triggers.len(), Ordering::Relaxed);
                    state.save_triggers(&triggers);
                }
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::TalkPost { mut draft } => {
                // The board keeps notes. A post of the older kind is refused
                // from an agent — whatever build of the tools it holds, which
                // is why it is said here and not only in the tool — and taken
                // from a person as what it is, something written down.
                if draft.kind == TalkKind::Message {
                    if !draft.author.voice.human {
                        bail!(
                            "the board keeps notes, written down for whoever comes later. Post \
                             it as a note if it will still be worth knowing tomorrow; say it to \
                             somebody with message_agent if it will not"
                        );
                    }
                    draft.kind = TalkKind::Note;
                }
                let message = state.talk()?.post(draft)?;
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Talk {
                        page: TalkPage {
                            messages: vec![message],
                            cursor: String::new(),
                            truncated: false,
                        },
                    },
                )
            }
            DaemonRequest::TalkRead { filter } => {
                let page = state.talk()?.read(&filter);
                write_response(writer, request_id, &DaemonResponse::Talk { page })
            }
            DaemonRequest::TalkStatus { label } => {
                let talk = state.talk()?;
                if let Some(label) = label {
                    talk.set_label(&label)?;
                }
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::TalkBoard {
                        state: talk.state(),
                    },
                )
            }
            DaemonRequest::TalkFetch { from, limit } => {
                let batch = state.talk()?.since(&from, limit);
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::TalkCarry {
                        messages: batch.messages,
                        low_water: batch.low_water,
                        added: 0,
                    },
                )
            }
            DaemonRequest::TalkDeliver {
                draft,
                deliver,
                reply_expected,
                submit,
            } => {
                let (message, delivery, reason) =
                    deliver_direct(state, draft, deliver, reply_expected, submit)?;
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::TalkDelivery {
                        message: Box::new(message),
                        delivery,
                        reason,
                    },
                )
            }
            DaemonRequest::DrainSessionInbox { session_id } => {
                let mut envelopes = Vec::new();
                {
                    let mut outbox = state
                        .outbox
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let before = outbox.len();
                    outbox.retain(|queued| {
                        if queued.session_id == session_id {
                            envelopes.push(queued.body.clone());
                            false
                        } else {
                            true
                        }
                    });
                    if outbox.len() != before {
                        state.save_outbox(&outbox);
                    }
                }
                let unread = envelopes.len();
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::SessionInbox { envelopes, unread },
                )
            }
            DaemonRequest::PeekSessionInbox {
                session_id,
                since_ts,
            } => {
                let queued_count = {
                    let outbox = state
                        .outbox
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    outbox
                        .iter()
                        .filter(|queued| queued.session_id == session_id)
                        .count()
                };
                let direct_count = state
                    .talk()
                    .map(|talk| {
                        let page = talk.read(&TalkFilter {
                            scope: Some("direct".into()),
                            session_id: Some(session_id.clone()),
                            limit: 32,
                            ..TalkFilter::default()
                        });
                        page.messages
                            .iter()
                            .filter(|msg| {
                                msg.ts > since_ts
                                    && msg
                                        .to
                                        .as_ref()
                                        .is_some_and(|to| to.session_id == session_id)
                                    && msg.author.voice.session_id.as_deref()
                                        != Some(session_id.as_str())
                            })
                            .count()
                    })
                    .unwrap_or(0);
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::SessionInbox {
                        envelopes: Vec::new(),
                        unread: queued_count.max(direct_count),
                    },
                )
            }
            DaemonRequest::DrainAlerts => {
                // The edges are marked on every classification pass; a
                // controller round takes them once and owns the telling. The
                // sessions map is read and let go before anything is built:
                // `take_parent_alert` snapshots, and a lock held across two
                // maps is how this daemon would stop.
                let sessions: Vec<_> = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .values()
                    .filter(|session| session.alert_pending.load(Ordering::Relaxed))
                    .cloned()
                    .collect();
                let alerts = sessions
                    .iter()
                    .filter_map(|session| session.take_parent_alert())
                    .collect();
                write_response(writer, request_id, &DaemonResponse::Alerts { alerts })
            }
            DaemonRequest::RelaySubmit {
                tool,
                arguments,
                session,
            } => {
                let id = state
                    .relay
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .submit(&tool, &arguments, &session, crate::relay::now_ms())?;
                write_response(writer, request_id, &DaemonResponse::RelayTicket { id })
            }
            DaemonRequest::RelayPoll { peers, via, who } => {
                let now = crate::relay::now_ms();
                let mut relay = state
                    .relay
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let jobs = relay.poll(now, peers, &via, &who);
                // Told back in the same breath: whatever other controllers
                // have said they can reach from here. This daemon carries
                // nothing itself — it only repeats what it was told, to the
                // one side that can act on it.
                let response = DaemonResponse::RelayWork {
                    jobs,
                    known: relay.peers(now),
                };
                drop(relay);
                write_response(writer, request_id, &response)
            }
            DaemonRequest::RelayPeers => {
                let now = crate::relay::now_ms();
                let relay = state
                    .relay
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let response = DaemonResponse::RelayReach {
                    peers: relay.peers(now),
                    attached: relay.attached(now),
                };
                drop(relay);
                write_response(writer, request_id, &response)
            }
            DaemonRequest::ChannelsPut { set } => {
                let mut channels = state
                    .channels
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let changed = channels.adopt(set);
                // Written while the lock is held so the file and the memory
                // never disagree about which revision this machine is at.
                let written = changed
                    .then(|| channels.save(&state.paths.channels))
                    .transpose();
                drop(channels);
                if let Err(error) = written {
                    return write_response(
                        writer,
                        request_id,
                        &DaemonResponse::Error {
                            message: format!("failed to store the channel set: {error:#}"),
                        },
                    );
                }
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::ChannelsGet => {
                let set = state
                    .channels
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .redacted();
                // Handed over and forgotten in the same breath. The dashboard
                // is the only thing that reads a chat, so it is the only place
                // these are of any use, and keeping a second copy here would
                // only be a second thing to keep in step.
                let receipts = std::mem::take(
                    &mut *state
                        .receipts
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                );
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Channels { set, receipts },
                )
            }
            DaemonRequest::ChannelSent { receipt } => {
                let mut receipts = state
                    .receipts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                receipts.push(receipt);
                let over = receipts.len().saturating_sub(crate::channel::RECEIPT_CAP);
                receipts.drain(..over);
                drop(receipts);
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::RelayComplete { id, ok, output } => {
                state
                    .relay
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .complete(&id, ok, output, crate::relay::now_ms());
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::RelayResult { id } => {
                let answer = state
                    .relay
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .result(&id, crate::relay::now_ms())?;
                write_response(writer, request_id, &DaemonResponse::Relayed { answer })
            }
            DaemonRequest::TalkClear => {
                let dropped = state.talk()?.clear()?;
                write_response(writer, request_id, &DaemonResponse::TalkCleared { dropped })
            }
            DaemonRequest::TalkAppend {
                messages,
                low_water,
                sender,
            } => {
                let added = state.talk()?.merge_from(
                    &sender,
                    TalkBatch {
                        messages,
                        low_water,
                    },
                )?;
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::TalkCarry {
                        messages: Vec::new(),
                        low_water: Default::default(),
                        added,
                    },
                )
            }
            // Waiting is read off the terminal's state now, never off words on
            // the screen; an older controller still sinking its patterns is
            // thanked and ignored.
            DaemonRequest::SetAttentionPatterns { .. } => {
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::ReadHistory {
                session_id,
                offset_from_bottom,
                lines,
                rendered,
                from_drawn,
            } => {
                let anchor = match from_drawn {
                    true => Anchor::Drawn,
                    false => Anchor::Grid,
                };
                let (history, columns, rows) =
                    if let Ok(session) = daemon_session(state, &session_id) {
                        let history =
                            session.read_history(offset_from_bottom, lines, rendered, anchor)?;
                        (
                            history,
                            session.columns.load(Ordering::Relaxed),
                            session.rows.load(Ordering::Relaxed),
                        )
                    } else {
                        let session = persisted_session(state, &session_id)?;
                        let history =
                            session.read_history(offset_from_bottom, lines, rendered, anchor)?;
                        (history, session.columns, session.rows)
                    };
                write_chunks(writer, stream::HISTORY, request_id, &history.rows)?;
                // The width the page was drawn at, which a rendered read may
                // have widened past the session's so nothing in the window was
                // clamped. A reader laying these rows out against the pane
                // would cut them at the wrong column.
                let columns = match history.columns {
                    0 => columns,
                    drawn => drawn,
                };
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::HistoryComplete {
                        total_lines: history.total_lines,
                        columns,
                        rows,
                        offset_from_bottom: history.offset_from_bottom,
                        rendered,
                        reached_start: history.reached_start,
                        alternate_screen: history.alternate_screen,
                    },
                )
            }
            DaemonRequest::SearchHistory {
                session_id,
                query,
                max_matches,
            } => {
                let matches = if let Ok(session) = daemon_session(state, &session_id) {
                    session.search_history(&query, max_matches.clamp(1, 50))?
                } else {
                    persisted_session(state, &session_id)?
                        .search_history(&query, max_matches.clamp(1, 50))?
                };
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::HistoryMatches { matches },
                )
            }
            DaemonRequest::SearchHistoryAll {
                query,
                max_matches,
                deep,
            } => {
                let max_matches = max_matches.clamp(1, 50);
                // Handles are taken under each lock and the searching is done
                // after letting go. A capture runs to hundreds of megabytes and
                // there are as many of them as the machine has ever held
                // conversations: holding the map shut for that long would stop
                // every other round on the machine, and this map is the one
                // typing into a session and opening its screen both go through.
                //
                // Live first and then the archive, which is the order
                // `ListSessions` answers in - a session is in one map or the
                // other, so nothing is searched twice.
                let live: Vec<Arc<ManagedSession>> = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .values()
                    .map(Arc::clone)
                    .collect();
                let filed: Vec<Arc<PersistedSession>> = state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .values()
                    .map(Arc::clone)
                    .collect();
                // A live session is in the pool whatever its capture weighs:
                // being open is what makes a session the one being asked about.
                // Filed ones are taken newest first until the budget is spent.
                let running: Vec<SearchableCapture> = live
                    .iter()
                    .filter_map(|session| session.searchable_capture())
                    .collect();
                let mut resting: Vec<SearchableCapture> = filed
                    .iter()
                    .filter_map(|session| session.searchable_capture())
                    .collect();
                drop(live);
                drop(filed);
                let skipped = match deep {
                    true => 0,
                    false => narrow_to_pool(&mut resting, SEARCH_POOL_BYTES),
                };
                let captures: Vec<SearchableCapture> = running.into_iter().chain(resting).collect();
                let searched = captures.len();
                let found = search_captures(&captures, &query, max_matches);
                let hits = captures
                    .into_iter()
                    .zip(found)
                    .filter_map(|((session_id, label, _), matches)| {
                        // A capture that cannot be read is a session the answer
                        // is silent about, the same as one that holds no match.
                        // The round is about the machine, and one unreadable
                        // file is no reason to refuse the rest of it.
                        let matches = matches.ok()?;
                        (!matches.is_empty()).then_some(DaemonHistorySearchHit {
                            session_id,
                            label,
                            matches,
                        })
                    })
                    .collect();
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::HistorySearch {
                        hits,
                        searched,
                        skipped,
                    },
                )
            }
            // Read by the runtime readers this daemon already uses to tell
            // which conversation a session is having — in Rust, on this side,
            // with no find, grep or sed on the machine and no transcript sent
            // over the wire to be picked through at the other end.
            DaemonRequest::ListThreads { kind, path, limit } => {
                let kind: AgentKind = kind.parse().map_err(|error: String| anyhow!(error))?;
                let threads = crate::native_history::resumable(kind, &path, limit)
                    .into_iter()
                    .map(|thread| DaemonThread {
                        id: thread.id,
                        source_path: thread.path.to_string_lossy().into_owned(),
                        updated_at: thread.updated_at,
                        title: thread.title,
                        first_message: thread.first_message,
                        last_message: thread.last_message,
                        profile: (kind == AgentKind::Agy)
                            .then(crate::profiles::ProfileStore::installed)
                            .flatten()
                            .and_then(|store| store.profile_of(&thread.path)),
                    })
                    .collect();
                write_response(writer, request_id, &DaemonResponse::Threads { threads })
            }
            DaemonRequest::ListDirectory { path } => write_response(
                writer,
                request_id,
                &DaemonResponse::Directory {
                    listing: native_list_directory(&path)?,
                },
            ),
            DaemonRequest::ListFiles { path } => write_response(
                writer,
                request_id,
                &DaemonResponse::Files {
                    listing: native_list_files(&path)?,
                },
            ),
            DaemonRequest::PreviewFile { path, limit } => write_response(
                writer,
                request_id,
                &DaemonResponse::Preview {
                    preview: native_preview_file(&path, limit.min(1024 * 1024))?,
                },
            ),
            DaemonRequest::Archive {
                session_id,
                keep_fleet,
            } => {
                // The one that was asked for goes first, then everything it
                // started: a master told that a child has just died is liable
                // to start a replacement, and a replacement started here would
                // not be in the list of what to close.
                // A session put down to come straight back (a profile switch)
                // must have let go of its conversation before the next one
                // copies it: the keeper's kill lands asynchronously.
                let running = keep_fleet
                    .then(|| daemon_session(state, &session_id).ok())
                    .flatten()
                    .and_then(|session| session.snapshot().pid);
                archive_one(state, &session_id)?;
                if let Some(pid) = running {
                    wait_for_exit(pid, Duration::from_secs(5));
                }
                if !keep_fleet {
                    close_fleet_below(state, &session_id, Closing::Archive);
                }
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::ListProfiles { refresh } => {
                let ttl = if refresh {
                    crate::profiles::USAGE_VIEW_REFRESH_TTL_SECS
                } else {
                    crate::profiles::USAGE_CACHE_TTL_SECS
                };
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Profiles {
                        profiles: profile_store(state)?.list_with_usage_ttl(None, &[], true, ttl),
                    },
                )
            }
            DaemonRequest::CreateProfile { name } => {
                let store = profile_store(state)?;
                store.create(name.trim())?;
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Profiles {
                        profiles: store.list(),
                    },
                )
            }
            DaemonRequest::DeleteProfile { name } => {
                let store = profile_store(state)?;
                let name = name.trim();
                if let Some(holder) = live_profile_holder(state, name) {
                    bail!(
                        "profile {name:?} is in use by live session {holder}; \
                         archive it or switch it to another profile first"
                    );
                }
                store.delete(name)?;
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Profiles {
                        profiles: store.list(),
                    },
                )
            }
            DaemonRequest::RenameProfile { from, to } => {
                let store = profile_store(state)?;
                let from = from.trim();
                let to = to.trim();
                if from != to
                    && let Some(holder) = live_profile_holder(state, from)
                {
                    bail!(
                        "profile {from:?} is in use by live session {holder}; \
                         archive it or switch it to another profile first"
                    );
                }
                store.rename(from, to)?;
                if from != to {
                    rename_profile_on_stopped_records(state, from, to);
                }
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Profiles {
                        profiles: store.list(),
                    },
                )
            }
            DaemonRequest::SetActiveProfile { name } => {
                let store = profile_store(state)?;
                store.set_active(Some(name.trim()))?;
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::Profiles {
                        profiles: store.list(),
                    },
                )
            }
            DaemonRequest::SetSessionProfileAuto {
                session_id,
                profile_auto,
            } => {
                match daemon_session(state, &session_id) {
                    Ok(session) => {
                        {
                            let mut guard = session
                                .metadata
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            guard.profile_auto = profile_auto;
                        }
                        session.persist_metadata()?;
                    }
                    Err(_) => {
                        let session = persisted_session(state, &session_id)?;
                        let metadata = {
                            let mut guard = session
                                .metadata
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            guard.profile_auto = profile_auto;
                            guard.clone()
                        };
                        session.persist(&metadata)?;
                    }
                }
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::Delete { session_id } => {
                delete_one(state, &session_id)?;
                close_fleet_below(state, &session_id, Closing::Delete);
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::SetLabel {
                session_id,
                label,
                role,
            } => {
                let label = label
                    .trim()
                    .chars()
                    .filter(|character| !character.is_control())
                    .collect::<String>();
                let clean_role = role.map(|value| {
                    value
                        .trim()
                        .chars()
                        .filter(|character| !character.is_control())
                        .collect::<String>()
                });
                match daemon_session(state, &session_id) {
                    Ok(session) => {
                        let mut guard = session
                            .metadata
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.label = label.clone();
                        if let Some(role) = clean_role {
                            guard.role = (!role.is_empty()).then_some(role);
                        }
                        drop(guard);
                        session.persist_metadata()?;
                    }
                    Err(_) => {
                        let session = persisted_session(state, &session_id)?;
                        let metadata = {
                            let mut metadata = session
                                .metadata
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            metadata.label = label.clone();
                            if let Some(role) = clean_role {
                                metadata.role = (!role.is_empty()).then_some(role);
                            }
                            metadata.clone()
                        };
                        session.persist(&metadata)?;
                    }
                }
                write_response(writer, request_id, &DaemonResponse::Ack)
            }
            DaemonRequest::RunShell {
                script,
                environment,
            } => {
                let mut command = Command::new("sh");
                // Not the identity of whoever started the daemon; what the
                // caller asked for is applied on top.
                scrub_inherited_session(&mut command);
                command.args(["-lc", &script]).envs(environment);
                let output = command
                    .output()
                    .context("failed to execute compatibility shell")?;
                write_chunks(writer, stream::STDOUT, request_id, &output.stdout)?;
                write_chunks(writer, stream::STDERR, request_id, &output.stderr)?;
                let exit_code = output
                    .status
                    .code()
                    .unwrap_or_else(|| output.status.signal().map_or(255, |signal| 128 + signal));
                write_response(
                    writer,
                    request_id,
                    &DaemonResponse::ShellComplete { exit_code },
                )
            }
        }
    }

    /// How often the retirement watch looks, and how long the daemon has to
    /// have nothing in hand before it stands down.
    const RETIREMENT_POLL: Duration = Duration::from_millis(500);
    const RETIREMENT_QUIET: Duration = Duration::from_secs(3);
    /// How long it holds out for that quiet before standing down regardless. A
    /// dashboard left attached to a pane overnight would otherwise keep a
    /// superseded build serving forever, and what waiting saves is one
    /// reconnect every client here already knows how to make.
    const RETIREMENT_DEADLINE: Duration = Duration::from_secs(300);

    fn prepare_handover(state: &Arc<DaemonState>) -> bool {
        let _registration = state
            .client_gate
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.draining.load(Ordering::Acquire) {
            return false;
        }
        if state.clients.load(Ordering::Acquire) == 1
            && state.in_flight.load(Ordering::Acquire) <= 1
        {
            // Live sessions no longer defer a handover: every session this
            // daemon serves is owned by its keeper process, which survives the
            // drain and is adopted by the next generation. Checking `in_flight`
            // ensures a recently disconnected client's still-running mutation
            // finishes before we retire.
            state.draining.store(true, Ordering::Release);
            return true;
        }
        // Other clients are attached, and stopping now would take their
        // connections with it. That used to be a flat refusal, which meant one
        // client that never lets go kept every later build out for the rest of
        // this daemon's life — and the MCP server holds its bridge open for as
        // long as an agent might use it, so on a machine with agents on it
        // there is always one. It is a postponement now: stand down as soon as
        // nothing would be lost, and after long enough even if something
        // would. A dropped connection is remade; a build that never arrives is
        // not.
        if !state.retiring.swap(true, Ordering::AcqRel) {
            spawn_retirement_watcher(Arc::clone(state));
        }
        false
    }

    /// Wait for a moment between things, then stop serving so the build that
    /// asked can take this daemon's place. Nothing here retires a session: the
    /// keepers own them and the next generation adopts them.
    fn spawn_retirement_watcher(state: Arc<DaemonState>) {
        thread::spawn(move || {
            let armed = Instant::now();
            let mut quiet_since = None;
            while !state.shutdown.load(Ordering::Acquire) {
                thread::sleep(RETIREMENT_POLL);
                if daemon_has_work_in_hand(&state) {
                    quiet_since = None;
                    if armed.elapsed() < RETIREMENT_DEADLINE {
                        continue;
                    }
                } else if quiet_since.get_or_insert_with(Instant::now).elapsed() < RETIREMENT_QUIET
                {
                    continue;
                }
                let _registration = state
                    .client_gate
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.draining.swap(true, Ordering::AcqRel) {
                    return;
                }
                state.shutdown.store(true, Ordering::Release);
                eprintln!(
                    "muxloomd is standing down so a newer build can take over; its sessions keep running"
                );
                return;
            }
        });
    }

    /// Whether stopping right now would cost a client something: an answer it
    /// is waiting for, or a session screen it is watching. Both come back on
    /// their own once the next daemon is up, but only after a visible gap.
    fn daemon_has_work_in_hand(state: &DaemonState) -> bool {
        if state.in_flight.load(Ordering::Acquire) > 0 {
            return true;
        }
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .any(|session| {
                !session
                    .subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_empty()
            })
    }

    /// Resolve a program name to an absolute path using `path_env`.
    ///
    /// The agent binary must come from the *launch* environment (PATH), never
    /// from the working directory being opened. portable-pty resolves a
    /// *relative* command against the spawn cwd before PATH, and accepts any
    /// existing filesystem entry — including a directory or non-executable file
    /// — as the target, so a `claude` entry inside the working directory would
    /// otherwise shadow the real CLI. Resolving to an absolute path here forces
    /// the intended binary regardless of the working directory contents.
    ///
    /// Returns:
    /// - the name unchanged if it already contains a path separator (an explicit
    ///   absolute/relative path the caller asked for), or
    /// - the absolute path of the first executable match on `path_env`, or
    /// - `None` for a bare name that is not found on PATH — the caller must then
    ///   refuse to launch rather than let portable-pty fall back to the cwd.
    fn resolve_executable_on_path(
        executable: &str,
        path_env: Option<&std::ffi::OsStr>,
    ) -> Option<std::ffi::OsString> {
        if executable.contains('/') {
            return Some(executable.into());
        }
        let path_env = path_env?;
        for dir in std::env::split_paths(path_env) {
            // An empty PATH entry means "current directory"; skipping it is what
            // keeps the working directory from shadowing the real executable.
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(executable);
            if is_executable_file(&candidate) {
                return Some(candidate.into_os_string());
            }
        }
        None
    }

    /// True if `path` resolves (following symlinks) to a regular file with at
    /// least one execute bit set.
    fn is_executable_file(path: &Path) -> bool {
        std::fs::metadata(path)
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }

    /// Remove the scratch folder a temporary session ran in. The name comes
    /// from the session id, which is validated before anything is created
    /// under it, so this can only ever delete a folder muxloom made — never a
    /// working directory a client named.
    fn remove_scratch_dir(paths: &DaemonPaths, session_id: &str) {
        if validate_session_id(session_id).is_err() {
            return;
        }
        let _ = fs::remove_dir_all(paths.scratch.join(session_id));
    }

    /// Drop the scratch folders of temporary sessions that no longer exist.
    /// Called once the generation knows which sessions it has: a daemon killed
    /// outright cannot clean up after itself, and its folders would otherwise
    /// stay until the machine is wiped.
    fn sweep_scratch_dirs(state: &Arc<DaemonState>) {
        let Ok(entries) = fs::read_dir(&state.paths.scratch) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let live = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&id);
            if !live {
                let _ = fs::remove_dir_all(entry.path());
                eprintln!("muxloomd removed the scratch folder of session {id}");
            }
        }
    }

    /// The sessions running in one folder, each with when it was launched -
    /// which is what pairs it off against a transcript. In milliseconds, the
    /// units the transcripts are read in; see [`launched_at_ms`].
    type NativeGroup = Vec<(u64, Arc<ManagedSession>)>;

    /// When a session was launched, in the units a transcript keeps its own
    /// clock in.
    ///
    /// A session records its launch in seconds - it is right there in the
    /// session id - while every time a transcript writes down, and the
    /// modification time of the file itself, is in milliseconds. Compared
    /// directly the launch looks like it happened decades before any
    /// conversation, which turns "the transcript that began nearest to this
    /// launch" into "the oldest transcript in the folder": a fresh agent
    /// listed under a name and a recap belonging to somebody else's work.
    fn launched_at_ms(created_at: u64) -> u64 {
        created_at.saturating_mul(1_000)
    }

    /// Keep reading what each session's runtime writes about itself.
    ///
    /// Nothing announces a transcript: the files belong to the CLI, live
    /// outside anything muxloom owns, and grow whenever a turn ends. So this
    /// looks on a slow round rather than being told — one thread for the whole
    /// daemon, and within it only the sessions and folders that have moved.
    fn spawn_native_history_reader(state: &Arc<DaemonState>) {
        let state = Arc::clone(state);
        thread::spawn(move || {
            let mut last_native = Instant::now();
            while !state.shutdown.load(Ordering::Acquire) && !state.draining.load(Ordering::Acquire)
            {
                thread::sleep(DRAIN_CHECK_POLL);
                if last_native.elapsed() >= NATIVE_POLL {
                    refresh_native_history(&state);
                    last_native = Instant::now();
                }
                check_and_failover_drained_agy_sessions(
                    &state,
                    DRAIN_FAILOVER_QUIET_MS,
                    DRAIN_FAILOVER_COOLDOWN_MS,
                );
            }
        });
    }

    /// One round: every live session whose runtime keeps a transcript, grouped
    /// by the folder it was started in. The grouping is the point — several
    /// agents can be running in one directory, and which conversation belongs
    /// to which of them is a question only the whole group can answer.
    fn refresh_native_history(state: &Arc<DaemonState>) {
        let sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Arc::clone)
            .collect::<Vec<_>>();
        let mut folders: HashMap<(AgentKind, String), NativeGroup> = HashMap::new();
        for session in sessions {
            if session.archived.load(Ordering::Relaxed) {
                continue;
            }
            let (kind, path, created_at, dead) = {
                let metadata = session
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (
                    metadata.kind.parse::<AgentKind>().ok(),
                    metadata.path.clone(),
                    metadata.created_at,
                    metadata.dead,
                )
            };
            let Some(kind) = kind.filter(|kind| kind.has_native_history() && !dead) else {
                continue;
            };
            folders
                .entry((kind, path))
                .or_default()
                .push((launched_at_ms(created_at), session));
        }
        for ((kind, path), mut group) in folders {
            // Oldest first, whatever order the map handed them over in: the
            // matching pairs sessions off against transcripts by when each
            // began, and it should not depend on a hash order.
            group.sort_by_key(|(created_at, _)| *created_at);
            refresh_native_folder(kind, &path, &group);
        }
    }

    /// The sessions running in one folder, and the transcripts in it.
    fn refresh_native_folder(kind: AgentKind, path: &str, group: &[(u64, Arc<ManagedSession>)]) {
        // A session that knows which file is its own only has to read that
        // file, and only when it has grown. Listing the folder is what costs,
        // so it happens only for a session still looking for its conversation.
        let looking = group
            .iter()
            .filter(|(_, session)| refresh_native_claim(kind, session))
            .map(|(created_at, session)| (*created_at, Arc::clone(session)))
            .collect::<Vec<_>>();
        if looking.is_empty() {
            return;
        }
        let has_seeded = looking.iter().any(|(_, session)| {
            session
                .native
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .seed
                .is_some()
        });
        let since = if has_seeded {
            0
        } else {
            looking
                .iter()
                .map(|(created_at, _)| *created_at)
                .min()
                .unwrap_or_default()
                .saturating_sub(crate::native_history::START_GRACE_MS)
        };
        let threads = crate::native_history::threads_for(kind, path, since);
        let now = now_ms();
        for (_, session) in &looking {
            session
                .native
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .scanned_at = now;
        }
        if threads.is_empty() {
            return;
        }
        // Every session in the folder, not just the ones looking: a session
        // that already has its conversation is what keeps the others off it.
        let facts = group
            .iter()
            .map(|(created_at, session)| session_facts(*created_at, session))
            .collect::<Vec<_>>();
        let picks = crate::native_history::assign_threads(&facts, &threads);
        for ((_, session), pick) in group.iter().zip(picks) {
            let Some(thread) = pick.and_then(|index| threads.get(index)) else {
                // Nothing here answers to this session. It falls back to what
                // can be read off its screen, and asks again next round.
                continue;
            };
            {
                let mut native = session
                    .native
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if native
                    .claim
                    .as_ref()
                    .is_some_and(|claim| claim.id == thread.id)
                {
                    continue;
                }
                native.claim = Some(NativeClaim {
                    id: thread.id.clone(),
                    path: thread.path.clone(),
                    read_at: thread.updated_at,
                    title: thread.title.clone(),
                    recap: thread.last_message.clone(),
                });
                // A claim just taken - or traded for a better one - has to
                // earn this round's check like any other; the pass below
                // closes it straight away when the first words already agree.
                native.claim_checked = false;
                native.claim_looks = 0;
            }
            // Outside the lock: persisting takes a snapshot, and a snapshot
            // reads the claim that was just made.
            if let Err(error) = session.persist_metadata() {
                eprintln!("muxloomd could not record what a session is reading: {error:#}");
            }
        }
        // The scan was this round's check. Whatever claim a session holds
        // now, held through the scan or just taken from it, agrees with the
        // transcript's own first words or the session keeps asking. Only a
        // positive agreement closes the guess: silence is the transcript
        // not having said its first thing yet, which is exactly when a
        // crossed claim is still worth catching.
        for (_, session) in group.iter() {
            let prompt = session
                .first_prompt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let mut native = session
                .native
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(claim) = native.claim.as_ref() else {
                continue;
            };
            if threads.iter().any(|thread| {
                thread.id == claim.id
                    && crate::native_history::first_text_agreement(
                        prompt.as_deref(),
                        thread.first_message.as_deref(),
                    ) == crate::native_history::FirstText::Match
            }) {
                native.claim_checked = true;
            }
        }
    }

    /// Bring one session's claimed transcript up to date, and say whether the
    /// folder still has to be looked through on its behalf.
    fn refresh_native_claim(kind: AgentKind, session: &Arc<ManagedSession>) -> bool {
        let claimed = {
            let native = session
                .native
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &native.claim {
                Some(claim) => Ok((
                    claim.id.clone(),
                    claim.path.clone(),
                    claim.read_at,
                    native.claim_checked,
                    native.claim_looks,
                    native.scanned_at,
                )),
                None => Err(native.scanned_at),
            }
        };
        let last_output = session.last_output.load(Ordering::Relaxed);
        let (id, path, read_at, checked, looks, scanned_at) = match claimed {
            Ok(claim) => claim,
            // Never matched. A session that has produced nothing since the
            // last look cannot have started writing a transcript either.
            Err(scanned_at) => return scanned_at == 0 || last_output > scanned_at,
        };
        // A claim taken on timing alone - never weighed against the first
        // words both accounts keep - is still a guess, and a crossed pair of
        // guesses is invisible from in here: each session reads the other's
        // conversation, sees a title and a recap, and has no reason to doubt.
        // Such a claim asks for the folder to be looked through a bounded
        // number of times, on rounds where its own session is talking, until
        // the first words say it is right or say whose it really is.
        if !checked
            && looks < NATIVE_CLAIM_CHECK_LOOKS
            && last_output > scanned_at
            && session
                .first_prompt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some()
        {
            session
                .native
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .claim_looks += 1;
            return true;
        }
        let written = crate::native_history::last_written(&path).unwrap_or_default();
        if written > read_at {
            let Some(thread) = crate::native_history::reread(kind, &path, &id) else {
                return false;
            };
            {
                let mut native = session
                    .native
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(claim) = native.claim.as_mut().filter(|claim| claim.id == id) else {
                    return false;
                };
                claim.read_at = thread.updated_at;
                // A read that lands mid-turn finds no answer and no name yet;
                // what the conversation said last is still the truth about it.
                if thread.title.is_some() {
                    claim.title = thread.title;
                }
                if thread.last_message.is_some() {
                    claim.recap = thread.last_message;
                }
            }
            if let Err(error) = session.persist_metadata() {
                eprintln!("muxloomd could not record what a session is reading: {error:#}");
            }
            return false;
        }
        // The transcript has stopped growing. That on its own says nothing:
        // an agent repaints its spinner the whole time it is thinking, so a
        // turn that runs for two minutes produces output continuously and
        // appends nothing until it answers. Reading that as "the words are
        // going somewhere else" is how a working session lost its name.
        //
        // What does mean it is a turn that went by the transcript entirely: a
        // prompt submitted after the transcript last grew, an answer that came
        // back, and quiet since. That is the shape of a conversation cleared
        // and started over, which is the case this is here for.
        //
        // Submitted, not merely typed. An arrow key pressed at an idle
        // session repaints the screen and appends nothing, and read as a
        // prompt it took the session's name away and barred it from ever
        // being matched to its own conversation again.
        let now = now_ms();
        let last_submission = session.last_submission.load(Ordering::Relaxed);
        let asked_and_answered = last_submission > written && last_output > last_submission;
        let quiet_since = now.saturating_sub(last_output) >= NATIVE_CLAIM_STALE_MS;
        if !asked_and_answered || !quiet_since {
            return false;
        }
        {
            let mut native = session
                .native
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            native.abandoned.push(id.clone());
            native.claim = None;
            native.scanned_at = 0;
            native.claim_checked = false;
            native.claim_looks = 0;
        }
        {
            // The name and the last answer belonged to that conversation, and
            // it is over. Better nothing than the wrong one until the session
            // is matched to whatever it is writing now. The thread itself
            // stays on the record - written there now, because until here it
            // was only ever read off the claim: it is what a resume of this
            // session reopens, and until the new transcript has been found
            // it is still the best account there is of which conversation
            // this was. A record with no thread at all cannot be resumed as
            // anything.
            let mut metadata = session
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            metadata.thread = Some(id);
            metadata.title = None;
        }
        if let Err(error) = session.persist_metadata() {
            eprintln!("muxloomd could not record what a session is reading: {error:#}");
        }
        true
    }

    /// What the matching is given to go on about one session.
    fn session_facts(created_at: u64, session: &Arc<ManagedSession>) -> NativeFacts {
        let first_prompt = session
            .first_prompt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let persisted = session
            .metadata
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .thread
            .clone();
        let native = session
            .native
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        NativeFacts {
            created_at,
            seed: native.seed.clone(),
            // A daemon that restarted holds no claim, but the one before it
            // wrote down which transcript this session was reading. The one
            // thing a record carries that was never a match is the seed it
            // was launched with, written on it as its thread from the start;
            // handed over as a claim it would be locked in as one, and for a
            // runtime that forks on resume the fork would never be found.
            claimed: native
                .claim
                .as_ref()
                .map(|claim| claim.id.clone())
                .or(persisted.filter(|thread| native.seed.as_deref() != Some(thread))),
            abandoned: native.abandoned.clone(),
            // What the daemon heard the session open with, in this
            // generation's own hearing or the last one's - taken before any
            // other lock here, so no path ever holds these two at once.
            first_prompt,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_session(
        state: &Arc<DaemonState>,
        session_id: String,
        kind: String,
        path: String,
        label: String,
        temporary: bool,
        executable: String,
        args: Vec<String>,
        environment: Vec<(String, String)>,
        created_at: u64,
        columns: u16,
        rows: u16,
        parent: Option<String>,
        powers: Option<crate::model::Powers>,
        opening: Option<String>,
        requested_profile: Option<String>,
    ) -> Result<Arc<ManagedSession>> {
        launch_session_with_policy(
            state,
            session_id,
            kind,
            path,
            label,
            temporary,
            executable,
            args,
            environment,
            created_at,
            columns,
            rows,
            parent,
            powers,
            opening,
            requested_profile,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_session_with_policy(
        state: &Arc<DaemonState>,
        session_id: String,
        kind: String,
        path: String,
        label: String,
        temporary: bool,
        executable: String,
        mut args: Vec<String>,
        environment: Vec<(String, String)>,
        created_at: u64,
        columns: u16,
        rows: u16,
        parent: Option<String>,
        powers: Option<crate::model::Powers>,
        opening: Option<String>,
        requested_profile: Option<String>,
        profile_auto_override: Option<bool>,
    ) -> Result<Arc<ManagedSession>> {
        validate_session_id(&session_id)?;
        // Nobody is in front of a session at the moment it starts, so it starts
        // in the runtime's unattended mode - and that is settled here rather
        // than taken on faith from whoever composed the command line. A muxloom
        // from an older build still launches through this daemon, and a session
        // it starts would otherwise sit on the first approval prompt with no
        // one to answer it.
        //
        // Which flags those are, and whether this executable is the runtime
        // itself rather than a wrapper around it, is
        // `runtime::missing_unattended_arguments`'s to answer - the same answer
        // the side that composed this command line got. They go in front,
        // because Codex reads a `resume` further along as its subcommand and
        // options come before it.
        if let Ok(kind) = kind.parse::<AgentKind>()
            && let Some(unattended) =
                crate::runtime::missing_unattended_arguments(kind, &executable, &args)
        {
            args.splice(
                0..0,
                unattended.iter().map(|argument| (*argument).to_string()),
            );
        }
        // A parent is a session id and is written down as given, even when it
        // names a session on another machine: it says which piece of work this
        // belongs to, and that is true wherever the parent runs. What it must
        // never be is this session, which would make a tree with a loop in it.
        let parent = parent
            .map(|parent| validate_session_id(&parent).map(|()| parent))
            .transpose()?
            .filter(|parent| *parent != session_id);
        let path = expand_home_path(&path);
        // A number already in use is a refusal or a revival, never a second
        // identity for one conversation. A running session holds its id
        // against a launch over it, and that is refused outright - shadowing
        // it would strand the running side's parent links and board threads
        // behind a number that now answers to someone else. An archived
        // record holds its number only for the conversation it recorded; a
        // launch arriving with that number is that conversation coming back,
        // and it revives the record in place - same id, label, parent,
        // creation and history file - instead of minting a fresh id the
        // children's parent links would not follow.
        let seed = kind
            .parse::<AgentKind>()
            .ok()
            .and_then(|kind| crate::native_history::resume_seed(kind, &args));
        let resuming = if temporary {
            if state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&session_id)
                || state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains_key(&session_id)
            {
                bail!("daemon session already exists: {session_id}");
            }
            None
        } else {
            resume_in_place(state, &session_id)?
        };
        // Everything below this line can still fail, and the record is out of
        // the index from here until the live session replaces it.
        let rollback = RevivalRollback::new(state, resuming.as_ref());
        // A temporary session runs in a folder of its own that muxloom makes
        // here and removes with it, whatever directory the client named. A
        // scratch chat that moves into the project you happened to have
        // selected leaves its droppings in a repository that never asked for
        // one, and there is nothing to keep afterwards by definition.
        //
        // The folder is this launch's until the live session holds its number.
        // Everything between those two points can fail - resolving the
        // program, recording the directory as trusted, writing the record,
        // starting the keeper - and a launch that fails at any of them never
        // becomes a session, so there is nothing that will ever end it, delete
        // it, or find it stale before the next daemon start.
        let (path, scratch_rollback) = if temporary {
            let scratch_rollback = ScratchRollback::new(&state.paths, &session_id);
            let scratch = state.paths.scratch.join(&session_id);
            fs::create_dir_all(&scratch)
                .with_context(|| format!("failed to create {}", scratch.display()))?;
            fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700))?;
            (
                scratch.to_string_lossy().into_owned(),
                Some(scratch_rollback),
            )
        } else {
            (path, None)
        };
        if !Path::new(&path).is_dir() {
            bail!("working directory does not exist: {path}");
        }
        // Nobody is in front of a session at the moment it starts, and before
        // a runtime will run at all it wants to know whether this directory
        // may be worked in. Asked on a screen no one is watching, that
        // question does not get answered: the session shows a dialog instead
        // of a prompt box, and a message sent to it waits for an input box
        // that never appears. The directory is the one this launch named -
        // muxloom's own scratch, or a path a person typed into a form - so
        // recording it as trusted says back what starting a session there
        // already said. Best effort: a config that cannot be written leaves
        // the launch exactly where it was, stopped on a dialog.
        if let Ok(kind) = kind.parse::<AgentKind>()
            && let Err(error) = crate::mcp_register::trust_directory_for_this_daemon(
                kind,
                Path::new(&path),
                state.paths.is_the_machines_own(),
            )
        {
            eprintln!("muxloomd could not record {path} as trusted for {kind}: {error:#}");
        }
        // A launch under a *new* id can still be somebody's resume: until
        // dashboards ask for the archived id itself, reopening a conversation
        // minted a fresh number, and that split is what orphaned fleets onto
        // dead master ids. Find the archived record this launch reopens -
        // same runtime, same folder, and its command line names the very
        // conversation the record was reading - and repair the split as this
        // launch happens: children repointed, alias written on both records.
        if let Some(wanted) = seed.as_deref()
            && let Some(holder) = live_native_holder(state, &kind, &path, Some(wanted))
            && holder != session_id
        {
            bail!(
                "conversation {wanted} is already open in live session {holder}; \
                 talk to it instead of resuming twice"
            );
        }
        let resumed_from: Option<DaemonSession> = match &resuming {
            Some(_) => None,
            None => archived_resume_match(state, &kind, &path, seed.as_deref()),
        };
        if let Some(previous) = &resumed_from {
            if let Some(caller_id) = parent.as_deref()
                && caller_is_restricted(state, caller_id)
                && !session_owns_record(state, caller_id, previous)
            {
                bail!(
                    "{} was not started by this session, and a session another agent started \
                     brings back only its own. Ask the agent that started you to resume it, or \
                     start a fresh session of your own.",
                    previous.id
                );
            }
            if let Some(successor) = resumed_successor(state, previous) {
                bail!(
                    "session {} was already resumed as {successor}, which is still live; \
                     talk to it instead of resuming twice",
                    previous.id
                );
            }
        }
        let carried = resuming.as_ref().or(resumed_from.as_ref());
        // What a resume carries with it, whatever number it comes back on:
        // a caller who passed no name means the one the conversation had,
        // and a master resumed on its own still hangs off whoever started
        // it. Reviving in place additionally keeps the record's own creation
        // - it is the same session, not a younger one wearing its number.
        let label = if label.trim().is_empty() {
            carried
                .map(|record| record.label.clone())
                .unwrap_or_else(|| label.clone())
        } else {
            label
        };
        let parent = carried.and_then(|record| record.parent.clone()).or(parent);
        let inherited_agy_policy = ancestor_agy_policy(state, parent.as_deref());
        let live_inherited_agy_policy = live_ancestor_agy_policy(state, parent.as_deref());
        // Which home an Agy session runs in, and whether it runs in `auto`
        // quota-aware load-balancing mode (`profile_auto == true`):
        // - Explicit `"auto"` enables `profile_auto` and picks the highest-quota
        //   signed-in profile.
        // - Another explicit profile name pins the session (`profile_auto = false`).
        // - Fresh subagents of an `auto`-mode Agy ancestor (`anc_auto == true`)
        //   are ALSO `auto` (`profile_auto = true`) and load-balance across
        //   signed-in profiles; fresh subagents of a pinned Agy ancestor
        //   strictly inherit that concrete profile (`profile_auto = false`).
        // - Fresh top-level launches honour the machine's active setting.
        let profile_home = if kind.parse::<AgentKind>() == Ok(AgentKind::Agy) {
            let store = profile_store(state)?;
            let agy_cmd = (!executable.trim().is_empty()).then_some(executable.as_str());
            if resuming.is_some()
                && parent.is_some()
                && requested_profile.is_some()
                && let Some((live_anc, live_anc_auto)) = &live_inherited_agy_policy
            {
                if *live_anc_auto {
                    if !crate::profiles::is_auto(requested_profile.as_deref()) {
                        bail!(
                            "cannot switch subagent {session_id} independently; \
                             its main agent runs in auto mode — switch the main agent instead"
                        );
                    }
                } else if crate::profiles::is_auto(requested_profile.as_deref()) {
                    bail!(
                        "cannot switch subagent {session_id} independently; \
                         switch its main agent instead"
                    );
                } else {
                    let requested_norm = crate::profiles::normalize(requested_profile.as_deref());
                    if requested_norm != *live_anc {
                        bail!(
                            "cannot switch subagent {session_id} to profile {} independently; \
                             its main agent runs in {} — switch the main agent instead",
                            crate::profiles::display(requested_norm.as_deref()),
                            crate::profiles::display(live_anc.as_deref()),
                        );
                    }
                }
            }
            let (profile, computed_auto) = if crate::profiles::is_auto(requested_profile.as_deref())
            {
                let picked = pick_balanced_profile(state, &store, agy_cmd, &environment)
                    .unwrap_or_else(|| store.active());
                (picked, true)
            } else {
                match requested_profile.as_deref() {
                    Some(name) => (crate::profiles::normalize(Some(name)), false),
                    None => match carried {
                        Some(record) => match live_inherited_agy_policy.clone() {
                            Some((_, true)) => {
                                let kept = crate::profiles::normalize(record.profile.as_deref());
                                let chosen = if profile_is_usable(&store, kept.as_deref()) {
                                    kept
                                } else {
                                    pick_balanced_profile(state, &store, agy_cmd, &environment)
                                        .unwrap_or(kept)
                                };
                                (chosen, true)
                            }
                            Some((live_anc, false)) => (live_anc, false),
                            None if record.profile_auto => {
                                let kept = crate::profiles::normalize(record.profile.as_deref());
                                let chosen = if profile_is_usable(&store, kept.as_deref()) {
                                    kept
                                } else {
                                    pick_balanced_profile(state, &store, agy_cmd, &environment)
                                        .unwrap_or(kept)
                                };
                                (chosen, true)
                            }
                            None => (crate::profiles::normalize(record.profile.as_deref()), false),
                        },
                        None => match inherited_agy_policy.clone() {
                            Some((anc_profile, true)) => {
                                let picked =
                                    pick_balanced_profile(state, &store, agy_cmd, &environment)
                                        .unwrap_or(anc_profile);
                                (picked, true)
                            }
                            Some((anc_profile, false)) => (anc_profile, false),
                            None if store.active_is_auto()
                                && crate::profiles::can_load_balance(&store.list()) =>
                            {
                                let picked =
                                    pick_balanced_profile(state, &store, agy_cmd, &environment)
                                        .unwrap_or_else(|| store.active());
                                (picked, true)
                            }
                            None => (store.active(), false),
                        },
                    },
                }
            };
            let profile_auto = profile_auto_override.unwrap_or(computed_auto);
            let home = store.prepare(profile.as_deref())?;
            // The conversation may have last been written in another
            // profile: bring the newest copy here before Agy opens it.
            if let Some(conversation) = seed.as_deref() {
                store
                    .bring_conversation(conversation, profile.as_deref())
                    .with_context(|| {
                        format!(
                            "copy conversation {conversation} into profile {}",
                            crate::profiles::display(profile.as_deref())
                        )
                    })?;
            }
            Some((profile, profile_auto, home))
        } else {
            None
        };
        if let Some((Some(_), _, home)) = &profile_home
            && let Err(error) =
                crate::mcp_register::trust_directory(home, AgentKind::Agy, Path::new(&path))
        {
            eprintln!(
                "muxloomd could not record {path} as trusted in {}: {error:#}",
                home.display()
            );
        }
        let created_at = resuming
            .as_ref()
            .map(|record| record.created_at)
            .unwrap_or(created_at);
        let executable = if executable.trim().is_empty() {
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
        } else {
            executable
        };
        // Work out the PATH the child will run with. portable-pty resolves a
        // *relative* program name (a bare `claude`) against the spawn cwd
        // *before* consulting PATH, and treats any existing entry there — even a
        // directory or a non-executable file — as a match. So a `claude` entry
        // inside the working directory would shadow the real CLI on PATH.
        // Resolve to an absolute path up front so the launch always uses the
        // intended binary regardless of what the working directory contains.
        let path_overridden = environment.iter().any(|(name, _)| name == "PATH");
        let prepended_path = if path_overridden {
            None
        } else {
            path_with_home_bin()
        };
        let child_path = if path_overridden {
            environment
                .iter()
                .find(|(name, _)| name == "PATH")
                .map(|(_, value)| std::ffi::OsString::from(value))
        } else {
            prepended_path.clone()
        };
        let program =
            resolve_executable_on_path(&executable, child_path.as_deref()).with_context(|| {
                format!(
                    "cannot launch '{executable}': not found on PATH; \
                     refusing to fall back to a same-named entry inside {path}"
                )
            })?;
        let agy_launch =
            (kind.parse::<AgentKind>() == Ok(AgentKind::Agy)).then(|| AgyLaunchTemplate {
                executable: executable.clone(),
                base_args: strip_agy_session_args(&args),
                environment: clean_agy_template_env(
                    &environment,
                    &state.paths.root.join("profiles"),
                ),
            });
        let started_with_cli_prompt = args.iter().any(|arg| {
            matches!(arg.as_str(), "--prompt-interactive" | "-i")
                || arg.starts_with("--prompt-interactive=")
        }) || (resuming.is_none() && opening.is_some());
        // The keeper applies environment pairs in order with later entries
        // winning, so the PATH override and the terminal identity fold in at
        // the end. Everything is resolved here: the keeper's behavior is
        // frozen, so it must never need to learn new launch rules.
        let mut keeper_environment = environment;
        if let Some(prepended_path) = prepended_path {
            keeper_environment.push(("PATH".into(), prepended_path.to_string_lossy().into_owned()));
        }
        // A profile is a home of its own; the user's own home needs nothing
        // said, and a value the controller's config set is left to win.
        // Non-default profiles also force Agy onto file-based token storage so
        // they never share the macOS login Keychain (or OS keyring) with the
        // user's default profile, and stamp `MUXLOOM_REAL_HOME` so any child
        // `muxloomd` invoked from inside the profile can restore the real home
        // instead of inheriting the longer profile sandbox path.
        if let Some((Some(_), _, home)) = &profile_home {
            if let Some(real_home) = crate::config::real_home_dir_option() {
                keeper_environment.push((
                    "MUXLOOM_REAL_HOME".into(),
                    real_home.to_string_lossy().into_owned(),
                ));
            }
            keeper_environment.push(("HOME".into(), home.to_string_lossy().into_owned()));
            keeper_environment.push((
                crate::profiles::AGY_FORCE_FILE_TOKEN_STORAGE_ENV.into(),
                "1".into(),
            ));
        }
        let stamped_profile = profile_home
            .as_ref()
            .map(|(profile, _, _)| crate::profiles::display(profile.as_deref()).to_string())
            .or_else(|| {
                inherited_agy_policy
                    .as_ref()
                    .map(|(profile, _)| crate::profiles::display(profile.as_deref()).to_string())
            });
        if let Some(profile_name) = stamped_profile {
            keeper_environment.push(("MUXLOOM_PROFILE".into(), profile_name));
        }
        let stamped_profile_auto = profile_home
            .as_ref()
            .map(|(_, auto, _)| *auto)
            .or_else(|| inherited_agy_policy.as_ref().map(|(_, auto)| *auto))
            .unwrap_or(false);
        if stamped_profile_auto {
            keeper_environment.push(("MUXLOOM_PROFILE_AUTO".into(), "1".into()));
        }
        keeper_environment.push(("TERM".into(), "xterm-256color".into()));
        keeper_environment.push(("COLORTERM".into(), "truecolor".into()));
        keeper_environment.push(("TERM_PROGRAM".into(), "muxloom".into()));
        // Who and where this session is. An agent running in it inherits these
        // when it starts its own MCP client, so posting to the board or being
        // written to by name needs nothing from the agent itself — and an
        // agent that guessed would guess wrong.
        if let Ok(talk) = state.talk() {
            keeper_environment.push(("MUXLOOM_MACHINE".into(), talk.origin()));
            keeper_environment.push(("MUXLOOM_MACHINE_LABEL".into(), talk.label()));
        }
        keeper_environment.push(("MUXLOOM_SESSION_ID".into(), session_id.clone()));
        keeper_environment.push(("MUXLOOM_SESSION_PATH".into(), path.clone()));
        // Who to answer. Absent on a session a person started, which has
        // nobody to report to and is not held to reporting to anybody.
        if let Some(parent) = parent.as_deref() {
            keeper_environment.push(("MUXLOOM_SESSION_PARENT".into(), parent.into()));
        }
        // Which piece of work this session is part of, for the task scope on
        // the board. Worked out once, here, because parentage is fixed at
        // launch: the chain a session hangs off cannot change under it later,
        // and nothing downstream should have to walk it again.
        let computed_task_root = task_root(state, &session_id, parent.as_deref());
        let env_role = keeper_environment
            .iter()
            .rev()
            .find(|(k, _)| k == "MUXLOOM_SESSION_ROLE")
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .or_else(|| carried.and_then(|record| record.role.clone()));
        let env_parent_machine = keeper_environment
            .iter()
            .rev()
            .find(|(k, _)| k == "MUXLOOM_SESSION_PARENT_MACHINE")
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .or_else(|| carried.and_then(|record| record.parent_machine.clone()));
        keeper_environment.push(("MUXLOOM_TASK_ROOT".into(), computed_task_root.clone()));
        if let Some(role) = &env_role {
            keeper_environment.push(("MUXLOOM_SESSION_ROLE".into(), role.clone()));
        }
        if let Some(parent_machine) = &env_parent_machine {
            keeper_environment.push((
                "MUXLOOM_SESSION_PARENT_MACHINE".into(),
                parent_machine.clone(),
            ));
        }
        keeper_environment.push(("MUXLOOM_SESSION_KIND".into(), kind.clone()));
        if !label.trim().is_empty() {
            keeper_environment.push(("MUXLOOM_SESSION_LABEL".into(), label.clone()));
        }
        // A revival in place that was told nothing takes what the record
        // already held: it is the same session coming back, not a new one
        // being started with nobody watching, and a resume that quietly handed
        // a subagent full powers would be a way to shed its limits by dying.
        //
        // So does a resume onto a new number: the label and the parent come
        // over from the archived record, and its limits have to come with
        // them, or a restricted subagent reopened from the picker came back
        // holding everything.
        let powers = powers.or_else(|| carried.and_then(|record| record.powers.clone()));
        // What the agent that asked for this session handed it. Set here and
        // nowhere else, so an agent cannot read its own limits off a variable
        // it could have written: the muxloom tools inside the session read
        // these, and only a launch puts them there. All three go in together
        // or none do — a variable that is absent means nobody said anything
        // about this session, which is what a person's own agent looks like,
        // and a half-written set would read as full powers on the missing
        // dial.
        if let Some(powers) = &powers {
            keeper_environment.push(("MUXLOOM_MAY_MESSAGE".into(), powers.reach.as_str().into()));
            keeper_environment.push(("MUXLOOM_MAY_LAUNCH".into(), powers.launches_list()));
            keeper_environment.push((
                "MUXLOOM_MAY_REACH_PERSON".into(),
                match powers.may_reach_person {
                    true => "yes".into(),
                    false => "no".into(),
                },
            ));
        }
        let history_path = state.paths.history.join(format!("{session_id}.ansi"));
        let metadata_path = state.paths.sessions.join(format!("{session_id}.json"));
        if !temporary {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&history_path)?;
        }
        // The command line was the one place that said outright which
        // conversation this launch means to reopen; the seed was read off it
        // above, before the id question was answered.
        let spec = keeper::KeeperSpec {
            session_id: session_id.clone(),
            program: program.to_string_lossy().into_owned(),
            args,
            environment: keeper_environment,
            cwd: path.clone(),
            columns: columns.max(20),
            rows: rows.max(5),
            history_path: (!temporary).then(|| history_path.clone()),
            socket_path: keeper::socket_path_for(&state.paths.keepers, &session_id),
        };
        let same_conversation = |record: &DaemonSession| {
            seed.is_some() && (record.thread == seed || record.seed == seed)
        };
        let mut metadata = DaemonSession {
            id: session_id.clone(),
            kind,
            path,
            label,
            temporary,
            created_at,
            // Live again: whatever this conversation's last ending was, it is
            // not where it sits in the archive any more.
            archived_at: None,
            pid: None,
            dead: false,
            archived: false,
            // Carry recap and title across the same conversation (whether
            // revived in place or reopened under a new id), or across a fresh
            // in-place revival. Reviving in place onto a *different* native
            // thread drops the old thread's recap/title/first_prompt so they
            // never contradict the newly chosen conversation.
            recap: carried
                .filter(|record| {
                    same_conversation(record) || (resuming.is_some() && seed.is_none())
                })
                .and_then(|record| record.recap.clone()),
            title: carried
                .filter(|record| {
                    same_conversation(record) || (resuming.is_some() && seed.is_none())
                })
                .and_then(|record| record.title.clone()),
            // A launch told to reopen a conversation knows which one from
            // the start, and says so before the transcript has grown by a
            // byte. It used to wait for the matcher, which reads only what
            // has been written since the launch - and a reopened conversation
            // nobody has typed into yet was written long before it. Archived
            // in that state the record named no conversation at all, and the
            // next resume of it had to ask which of the folder's it meant.
            //
            // The seed is that conversation, whatever the record was on
            // before. Preferring the record's old thread put a revival onto a
            // different conversation back on the one it left: the matcher
            // took the old thread for a claim this session had inherited, and
            // the session archived as the conversation nobody had reopened.
            thread: seed.clone(),
            seed: seed.clone(),
            // A launch that reopens a thread reopens the conversation that
            // opened with those words too. One that starts fresh is being
            // told here what it was started with, because the caller wrote
            // the command line and so knows - and only where it has not been
            // told does the recorder fill this in from the first substantial
            // submission, which by then is whatever somebody said to the
            // session rather than what the session was opened with.
            first_prompt: carried
                .filter(|record| same_conversation(record))
                .and_then(|record| record.first_prompt.clone())
                .or(opening),
            working: false,
            needs_attention: false,
            attention_reason: None,
            composer: None,
            parent,
            // Kept so a resume can hand over the same thing again, and so the
            // next launch of this session stamps the same environment.
            powers,
            resumed_from: resumed_from.as_ref().map(|record| record.id.clone()),
            // Live again under its own number, so whatever it was once
            // resumed as is not where it lives now. Carried over, the old
            // successor hid this running session from every listing that
            // folds a superseded record into its successor.
            resumed_to: None,
            // Starting a session is using it — reviving an old one most of all,
            // which would otherwise sort by when it was last used before it was
            // put down.
            used_at: Some(now_secs()),
            profile_auto: profile_home
                .as_ref()
                .is_some_and(|(_, profile_auto, _)| *profile_auto),
            profile: profile_home.and_then(|(profile, _, _)| profile),
            task_root: Some(computed_task_root),
            role: env_role,
            parent_machine: env_parent_machine,
        };
        // The record precedes the keeper so a crash between the two leaves a
        // session that can be retired, never a keeper nothing knows about.
        persist_session_metadata(&metadata_path, &metadata)?;
        let (mut stream, status) = match start_keeper(state, &spec) {
            Ok(connection) => connection,
            Err(error) => {
                if resuming.is_some() {
                    // A revival that never got its keeper must leave the
                    // archive exactly as it found it - the rollback does that
                    // on the way out - and the record and its history file
                    // both predate this launch, so neither is this launch's to
                    // delete.
                    return Err(error);
                }
                let _ = fs::remove_file(&metadata_path);
                if temporary {
                    remove_scratch_dir(&state.paths, &session_id);
                } else {
                    let _ = fs::remove_file(&history_path);
                }
                return Err(error);
            }
        };
        let keeper_stream = match stream.try_clone().context("failed to clone keeper stream") {
            Ok(cloned) => cloned,
            Err(error) => {
                let _ = keeper::write_frame(&mut stream, keeper::frame::QUIT, &[]);
                if resuming.is_none() {
                    let _ = fs::remove_file(&metadata_path);
                    if !temporary {
                        let _ = fs::remove_file(&history_path);
                    }
                }
                return Err(error);
            }
        };
        metadata.pid = status.child_pid;
        let first_prompt = metadata.first_prompt.clone();
        // Output the child produced before the keeper connection existed - the
        // first prompt of a fast-starting agent - is only in the history file,
        // and a revival's file holds the whole of the conversation before it.
        // The greeting's byte count splits the transcript exactly, so replaying
        // that prefix leaves the screen gapless and duplicate-free. Taken here
        // rather than after the session is built, because how much of the log
        // this hands to the line counter is what the rest of the log has to be
        // measured around.
        let replay = (!temporary)
            .then(|| {
                history_replay_with_modes(
                    &history_path,
                    status.history_bytes,
                    RECENT_OUTPUT_LIMIT as u64,
                )
            })
            .flatten();
        let session = Arc::new(ManagedSession {
            metadata: Mutex::new(metadata),
            keeper: Mutex::new(keeper_stream),
            // This daemon has owned the PTY since before the child's first
            // byte, so whatever the screen comes to show is this session's
            // own. Nothing has been asked of it yet.
            last_output: AtomicU64::new(now_ms()),
            last_input: AtomicU64::new(0),
            last_submission: AtomicU64::new(0),
            subscribers: Mutex::new(HashMap::new()),
            resize_lock: Mutex::new(()),
            screen: Mutex::new(vt100::Parser::new(rows.max(5), columns.max(20), 0)),
            screen_seq: AtomicU64::new(0),
            screen_text: Mutex::new(None),
            inline: Mutex::new(InlineScrollback::with_primary_snapshot()),
            activity: Mutex::new(ActivityTracker::default()),
            draft_watch: Mutex::new(None),
            // A revival that reopens the thread carries the opening words too;
            // a fresh session starts with nothing heard, and the recorder
            // holds the first substantial submission. A launch told to reopen
            // a thread is a third case: this daemon spawned the child, but
            // the conversation opened before it heard anything - and the CLI
            // replays that opening into whatever file it writes now - so what
            // it hears first is not the first thing the person said.
            first_prompt: Mutex::new(first_prompt),
            first_prompt_armed: AtomicBool::new(seed.is_none()),
            screen_rebuilt: AtomicBool::new(false),
            screen_recap: Mutex::new(None),
            screen_settled: AtomicBool::new(false),
            notice: Mutex::new(None),
            alert_pending: AtomicBool::new(false),
            alert_edge: Mutex::new(None),
            native: Mutex::new(NativeLink {
                seed,
                ..NativeLink::default()
            }),
            // Everything the log held that the replay below will not hand to
            // the counter: nothing at all for a fresh launch, and for a
            // revival the whole of the log its session left behind, bar the
            // tail being replayed onto the screen.
            inherited_bytes: status
                .history_bytes
                .saturating_sub(replay.as_ref().map_or(0, |(_, bytes)| bytes.len() as u64)),
            inherited_lines: OnceLock::new(),
            history_path,
            metadata_path,
            discarded: Mutex::new(false),
            persisting: Mutex::new(()),
            archived: AtomicBool::new(false),
            line_count: AtomicUsize::new(0),
            columns: AtomicU16::new(columns.max(20)),
            rows: AtomicU16::new(rows.max(5)),
            resize_gen: AtomicU64::new(0),
            live_output_heard: AtomicBool::new(false),
            live_composer_ready: AtomicBool::new(false),
            live_screen: Mutex::new(
                resuming
                    .is_some()
                    .then(|| vt100::Parser::new(rows.max(5), columns.max(20), 0)),
            ),
            manual_stop_latched: AtomicBool::new(false),
            turn_active_since_submit: AtomicBool::new(started_with_cli_prompt),
            drain_handled_seq: AtomicU64::new(0),
            last_drain_failover_ms: AtomicU64::new(0),
            agy_launch,
        });
        struct KeeperRollback {
            session: Option<Arc<ManagedSession>>,
            fresh: bool,
            temporary: bool,
        }
        impl Drop for KeeperRollback {
            fn drop(&mut self) {
                if let Some(session) = self.session.take() {
                    let _ = session.keeper_frame(keeper::frame::QUIT, &[]);
                    if self.fresh {
                        let _ = fs::remove_file(&session.metadata_path);
                        if !self.temporary {
                            let _ = fs::remove_file(&session.history_path);
                        }
                    }
                }
            }
        }
        let mut keeper_rollback = KeeperRollback {
            session: Some(Arc::clone(&session)),
            fresh: resuming.is_none(),
            temporary,
        };
        if let Some((mode_seed, head)) = replay {
            if !mode_seed.is_empty() {
                session.record_output_at(&mode_seed, 0);
            }
            session.record_output_at(&head, 0);
        }
        session.persist_metadata()?;
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.clone(), Arc::clone(&session));
        keeper_rollback.session = None;
        // The folder has a session that will end with it now, so it is no
        // longer a failed launch's to take back.
        if let Some(scratch_rollback) = scratch_rollback {
            scratch_rollback.kept();
        }
        rollback.replaced();
        // The split is recorded only once it is real: the keeper is connected
        // and the successor already holds its number in the live map. Written
        // any earlier, a launch that failed on its way to a keeper took the
        // archived master's fleet with it - repointing children onto a number
        // nothing answered and leaving the archive naming a successor that
        // never existed - and the failure path only removes the new record, so
        // nothing put either back. Every fallible step is behind us now.
        if let Some(previous) = &resumed_from {
            // Every child still naming the retired id moves to this one, and
            // both records carry the alias so the move can be followed in
            // either direction afterwards.
            let moved = reparent_children(state, &previous.id, &session_id);
            mark_resumed_to(state, &previous.id, &session_id);
            eprintln!(
                "muxloomd resumed archived session {} as {session_id} with {moved} children repointed",
                previous.id
            );
        }
        spawn_session_reader(state, Arc::clone(&session), stream);
        Ok(session)
    }

    /// The archived record a launch has taken out of the index, put back if
    /// the launch does not go on to replace it.
    ///
    /// Taking the record is how a revival comes back as itself, but a launch
    /// can still fail afterwards for reasons that have nothing to do with the
    /// archive - the folder it ran in is gone, its CLI is no longer installed,
    /// the keeper will not start - and the record is then the only copy of who
    /// that session was. Left out of the index it is not merely invisible: the
    /// next attempt on the same number finds nothing to revive, so it mints a
    /// fresh conversation wearing the number and writes over the record's
    /// metadata, and the label, the parent, the creation time and the children
    /// hanging off it are gone for good. So the take is undone on every way
    /// out but the one that succeeds.
    struct RevivalRollback<'a> {
        state: &'a DaemonState,
        record: Option<&'a DaemonSession>,
    }

    impl<'a> RevivalRollback<'a> {
        fn new(state: &'a DaemonState, record: Option<&'a DaemonSession>) -> Self {
            Self { state, record }
        }

        /// The launch reached the point where the live session holds the
        /// number, so there is nothing left to put back.
        fn replaced(mut self) {
            self.record = None;
        }
    }

    impl Drop for RevivalRollback<'_> {
        fn drop(&mut self) {
            let Some(record) = self.record.take() else {
                return;
            };
            // The file goes back whatever the index says, because a launch
            // that got as far as writing its own metadata has already written
            // over the record's - and being in the map says nothing about
            // that. A revival in place leaves the ended session in the live
            // index all the way through the launch, and a keeper that would
            // not start still wrote a fresh live record over the archived
            // one; the map answering for the number only means the rollback
            // has no index work to do. Rewriting the old record is idempotent
            // when the launch never reached that write.
            let path = self
                .state
                .paths
                .sessions
                .join(format!("{}.json", record.id));
            let _ = persist_session_metadata(&path, record);
            // Back into the index it came out of, and no other. A session
            // this daemon ran itself and has not reloaded since sits among
            // the live records however it ended, and the take leaves it
            // there; filing it under the archive instead would be worse than
            // losing it, because a record in the archive that never reached
            // the archive is one `resume_in_place` refuses to hand back at
            // all - the number would answer nothing and revive as nothing
            // until the daemon restarted.
            if self
                .state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&record.id)
            {
                return;
            }
            // Read back rather than trusted, so what returns to the index is
            // what a restart would find there.
            if let Ok(Some((id, entry))) = load_persisted_session(&self.state.paths, &path) {
                self.state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(id, entry);
            }
        }
    }

    /// The scratch folder a temporary launch made, and has not yet handed to a
    /// live session.
    ///
    /// The folder is created before the launch does anything else that can
    /// fail, and only the launch that ends with a session in the map may keep
    /// it. A temporary session that never becomes one has no record to end, no
    /// entry to delete, and nothing the UI can show, so nothing else will ever
    /// clean the folder up - only the sweep at the next daemon start, which a
    /// daemon that stays up for days never reaches. So every way out that is
    /// not a live session takes it back here, and the successful one disarms
    /// the guard once the session holds its number.
    struct ScratchRollback<'a> {
        paths: &'a DaemonPaths,
        session_id: &'a str,
        armed: bool,
    }

    impl<'a> ScratchRollback<'a> {
        fn new(paths: &'a DaemonPaths, session_id: &'a str) -> Self {
            Self {
                paths,
                session_id,
                armed: true,
            }
        }

        /// The launch reached the point where the live session holds the
        /// number, so the folder is its to keep and its to remove with it.
        fn kept(mut self) {
            self.armed = false;
        }
    }

    impl Drop for ScratchRollback<'_> {
        fn drop(&mut self) {
            if self.armed {
                remove_scratch_dir(self.paths, self.session_id);
            }
        }
    }

    /// Reclaim a session id for the record that already holds it, or say the
    /// id is taken. `Ok(Some(record))` hands the launch the archived record
    /// this very id names - out of the daemon's index, its metadata left on
    /// disk only until the revived record replaces it - because a launch
    /// arriving with an archived session's number *is* that conversation
    /// coming back, and it must come back as itself: the same id children and
    /// board threads still name, the same label, the same history file. A
    /// running session holding the id is a refusal, never a shadow: one
    /// conversation never gets two ids, and one id never gets two.
    /// The machine's Agy profiles, kept beside the rest of this daemon's state.
    fn profile_store(state: &DaemonState) -> Result<crate::profiles::ProfileStore> {
        let home = crate::config::real_home_dir_option().context("HOME is not set")?;
        Ok(crate::profiles::ProfileStore::new(
            state.paths.root.join("profiles"),
            home,
        ))
    }

    /// The `(profile, profile_auto)` policy of the nearest Agy ancestor of
    /// `parent`, walking up the full parent chain (cycle-guarded); `profile` is
    /// `None` for one running in the user's own home (`default`).
    fn ancestor_agy_policy(
        state: &DaemonState,
        parent: Option<&str>,
    ) -> Option<(Option<String>, bool)> {
        let mut current = parent.map(str::to_string);
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = current {
            if !seen.insert(id.clone()) {
                break;
            }
            let record = daemon_session(state, &id)
                .map(|session| session.snapshot())
                .or_else(|_| persisted_session(state, &id).map(|session| session.snapshot()))
                .ok()?;
            if record.kind.parse::<AgentKind>() == Ok(AgentKind::Agy) {
                return Some((record.profile, record.profile_auto));
            }
            current = record.parent;
        }
        None
    }

    /// The `(profile, profile_auto)` policy of the nearest *live* Agy ancestor
    /// of `parent`, walking up the full parent chain (cycle-guarded).
    fn live_ancestor_agy_policy(
        state: &DaemonState,
        parent: Option<&str>,
    ) -> Option<(Option<String>, bool)> {
        let mut current = parent.map(str::to_string);
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = current {
            if !seen.insert(id.clone()) {
                break;
            }
            let record = daemon_session(state, &id)
                .map(|session| session.snapshot())
                .or_else(|_| persisted_session(state, &id).map(|session| session.snapshot()))
                .ok()?;
            if !record.dead
                && !record.archived
                && record.kind.parse::<AgentKind>() == Ok(AgentKind::Agy)
            {
                return Some((record.profile, record.profile_auto));
            }
            current = record.parent;
        }
        None
    }

    /// Whether `profile` still exists on disk, is signed in, and is not known
    /// to be completely exhausted (`0%` remaining).
    fn profile_is_usable(store: &crate::profiles::ProfileStore, profile: Option<&str>) -> bool {
        if !store.exists(profile) {
            return false;
        }
        let wanted = crate::profiles::display(profile);
        store
            .list()
            .into_iter()
            .find(|info| info.name == wanted)
            .is_some_and(|info| {
                info.signed_in
                    && info
                        .usage
                        .as_ref()
                        .and_then(crate::profiles::ProfileUsage::effective_remaining_pct)
                        != Some(0)
            })
    }

    /// Count currently live Agy sessions per concrete profile name (`default`
    /// for `None`), used to break ties in quota-aware load balancing.
    fn live_agy_profile_counts(state: &DaemonState) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        let guard = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for session in guard.values() {
            let record = session.snapshot();
            if !record.dead
                && !record.archived
                && record.kind.parse::<AgentKind>() == Ok(AgentKind::Agy)
            {
                let name = crate::profiles::display(record.profile.as_deref()).to_string();
                *counts.entry(name).or_insert(0) += 1;
            }
        }
        counts
    }

    /// Pick a concrete profile via quota-aware load balancing; returns
    /// `Some(None)` when `default` wins, `Some(Some(name))` for a named
    /// profile, or `None` if no signed-in profile exists.
    fn pick_balanced_profile(
        state: &DaemonState,
        store: &crate::profiles::ProfileStore,
        agy_cmd: Option<&str>,
        env: &[(String, String)],
    ) -> Option<Option<String>> {
        let profiles = store.list_with_usage(agy_cmd, env, true);
        let live_counts = live_agy_profile_counts(state);
        crate::profiles::pick_load_balanced(&profiles, &live_counts)
            .map(|name| crate::profiles::normalize(Some(&name)))
    }

    /// Inspect live root Agy sessions for automatic quota-drain stops and switch
    /// any drained session onto an available signed-in profile, reviving its
    /// conversation in place with `--resume` and queueing `"continue"`.
    fn check_and_failover_drained_agy_sessions(
        state: &Arc<DaemonState>,
        min_quiet_ms: u64,
        cooldown_ms: u64,
    ) {
        if state.shutdown.load(Ordering::Acquire) || state.draining.load(Ordering::Acquire) {
            return;
        }
        let candidates: Vec<Arc<ManagedSession>> = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Arc::clone)
            .collect();
        let now = now_ms();
        for session in candidates {
            if session.stopped()
                || session.temporary()
                || !session.live_output_heard.load(Ordering::Acquire)
                || !session.turn_active_since_submit.load(Ordering::Acquire)
                || session.manual_stop_latched.load(Ordering::Acquire)
            {
                continue;
            }
            let seq = session.screen_seq.load(Ordering::Acquire);
            if seq == 0 || session.drain_handled_seq.load(Ordering::Acquire) == seq {
                continue;
            }
            let last_failover = session.last_drain_failover_ms.load(Ordering::Acquire);
            if last_failover != 0 && now.saturating_sub(last_failover) < cooldown_ms {
                continue;
            }
            let (is_root_agy, session_id) = {
                let meta = session
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (
                    meta.parent.is_none()
                        && !meta.dead
                        && !meta.archived
                        && meta.kind.parse::<AgentKind>() == Ok(AgentKind::Agy),
                    meta.id.clone(),
                )
            };
            if !is_root_agy {
                continue;
            }
            let activity = session
                .activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .report(now);
            if activity.quiet_ms < min_quiet_ms {
                continue;
            }
            let snapshot = session.snapshot();
            if snapshot.dead || snapshot.archived || snapshot.working {
                continue;
            }
            if session.manual_stop_latched.load(Ordering::Acquire) {
                session.drain_handled_seq.store(seq, Ordering::Release);
                continue;
            }
            let last_input = session.last_input.load(Ordering::Relaxed);
            let live_notice = activity
                .notice
                .as_ref()
                .filter(|notice| notice.at != 0 && notice.at > last_input)
                .map(|notice| notice.text.as_str());
            let screen = session.visible_screen();
            if !crate::runtime::agy_screen_shows_quota_drain(&screen, live_notice) {
                session.drain_handled_seq.store(seq, Ordering::Release);
                continue;
            }
            if let Err(error) = failover_drained_agy_session(state, &session, &session_id, seq) {
                eprintln!(
                    "muxloomd could not fail over drained Agy session {session_id}: {error:#}"
                );
            }
        }
    }

    fn failover_drained_agy_session(
        state: &Arc<DaemonState>,
        session: &Arc<ManagedSession>,
        session_id: &str,
        seq: u64,
    ) -> Result<()> {
        let store = profile_store(state)?;
        let template = session
            .agy_launch
            .clone()
            .unwrap_or_else(AgyLaunchTemplate::default_agy);
        let agy_cmd =
            (!template.executable.trim().is_empty()).then_some(template.executable.as_str());
        let probe_started_secs = now_secs();
        let profiles = store.list_with_usage_ttl(agy_cmd, &template.environment, true, 0);

        let current_norm = crate::profiles::normalize(
            session
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .profile
                .as_deref(),
        );
        let current_display = crate::profiles::display(current_norm.as_deref()).to_string();
        let current_usage = profiles
            .iter()
            .find(|p| p.name == current_display)
            .and_then(|p| p.usage.clone());

        // If a fresh quota probe shows every bucket on the current profile still
        // has comfortable remaining quota (> 5%), treat the screen text as a
        // false positive (for example, printed log output) rather than killing a
        // healthy session.
        let authoritative_healthy = current_usage.as_ref().is_some_and(|usage| {
            #[cfg(not(test))]
            let fresh = usage.updated_at >= probe_started_secs.saturating_sub(2);
            #[cfg(test)]
            let fresh = usage.updated_at > 0 && probe_started_secs > 0;
            fresh && usage.effective_remaining_pct().is_some_and(|pct| pct > 5)
        });
        if authoritative_healthy {
            session.drain_handled_seq.store(seq, Ordering::Release);
            return Ok(());
        }

        let gemini_drained = current_usage.as_ref().is_some_and(|u| {
            u.gemini_5h_pct.is_some_and(|p| p <= 5) || u.gemini_weekly_pct.is_some_and(|p| p <= 5)
        });
        let third_party_drained = current_usage.as_ref().is_some_and(|u| {
            u.third_party_5h_pct.is_some_and(|p| p <= 5)
                || u.third_party_weekly_pct.is_some_and(|p| p <= 5)
        });

        let mut candidates: Vec<crate::profiles::ProfileInfo> = profiles
            .iter()
            .filter(|p| {
                p.signed_in
                    && p.name != current_display
                    && p.usage
                        .as_ref()
                        .and_then(crate::profiles::ProfileUsage::effective_remaining_pct)
                        != Some(0)
            })
            .cloned()
            .collect();
        if candidates.is_empty() && (gemini_drained || third_party_drained) {
            candidates = profiles
                .iter()
                .filter(|p| {
                    if !p.signed_in || p.name == current_display {
                        return false;
                    }
                    let Some(u) = p.usage.as_ref() else {
                        return false;
                    };
                    let gemini_ok = !gemini_drained
                        || (u.gemini_5h_pct.unwrap_or(100) > 5
                            && u.gemini_weekly_pct.unwrap_or(100) > 5);
                    let tp_ok = !third_party_drained
                        || (u.third_party_5h_pct.unwrap_or(100) > 5
                            && u.third_party_weekly_pct.unwrap_or(100) > 5);
                    gemini_ok && tp_ok
                })
                .cloned()
                .collect();
        }
        let live_counts = live_agy_profile_counts(state);
        let Some(next_name) = crate::profiles::pick_load_balanced(&candidates, &live_counts) else {
            session.drain_handled_seq.store(seq, Ordering::Release);
            return Ok(());
        };

        // Ensure any newly created Agy conversation transcript is matched onto
        // the session before reading `snapshot.thread`.
        refresh_native_history(state);

        let _drain_guard = state
            .client_gate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _launch_guard = state
            .launch_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.draining.load(Ordering::Acquire) || state.shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        let still_same = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .is_some_and(|tracked| Arc::ptr_eq(tracked, session));
        if !still_same || session.stopped() || session.manual_stop_latched.load(Ordering::Acquire) {
            return Ok(());
        }
        let snapshot = session.snapshot();
        if snapshot.dead || snapshot.archived || snapshot.working {
            return Ok(());
        }
        let thread = snapshot.thread.clone().or_else(|| snapshot.seed.clone());
        let first_prompt = snapshot.first_prompt.clone();
        if thread.is_none() && first_prompt.is_none() {
            session.drain_handled_seq.store(seq, Ordering::Release);
            return Ok(());
        }

        store.mark_profile_exhausted(current_norm.as_deref(), now_secs());

        let mut relaunch_args = template.base_args.clone();
        let resume_with_continue = if let Some(conv_id) = &thread {
            relaunch_args.extend(["--resume".into(), conv_id.clone()]);
            true
        } else if let Some(prompt) = &first_prompt {
            relaunch_args.extend(["--prompt-interactive".into(), prompt.clone()]);
            false
        } else {
            false
        };

        let note = format!(
            "\r\n[muxloom] profile {current_display} exhausted quota; switching to {next_name} and continuing…\r\n"
        );
        let _ = append_history_note(&session.history_path, note.as_bytes());

        let old_pid = snapshot.pid;
        let cols = session.columns.load(Ordering::Relaxed);
        let rows = session.rows.load(Ordering::Relaxed);
        let was_profile_auto = snapshot.profile_auto;
        archive_one(state, session_id)?;
        if let Some(pid) = old_pid {
            wait_for_exit(pid, Duration::from_secs(5));
        }

        let revived = launch_session_with_policy(
            state,
            session_id.to_string(),
            "agy".into(),
            snapshot.path.clone(),
            snapshot.label.clone(),
            false,
            template.executable.clone(),
            relaunch_args,
            template.environment.clone(),
            snapshot.created_at,
            cols,
            rows,
            None,
            snapshot.powers.clone(),
            first_prompt,
            Some(next_name.clone()),
            Some(was_profile_auto),
        )?;
        revived
            .last_drain_failover_ms
            .store(now_ms(), Ordering::Release);

        // When the main agent is pinned (`!was_profile_auto`), also migrate any
        // idle Agy subagents on the drained profile that have a resumable thread
        // so the pinned fleet stays unified on `next_name`.
        if !was_profile_auto {
            let idle_children: Vec<Arc<ManagedSession>> = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .values()
                .filter(|candidate| !candidate.stopped() && candidate.session_id() != session_id)
                .map(Arc::clone)
                .collect();
            for child in idle_children {
                let child_snap = child.snapshot();
                if child_snap.dead
                    || child_snap.archived
                    || child_snap.working
                    || child_snap.temporary
                    || child_snap.kind.parse::<AgentKind>() != Ok(AgentKind::Agy)
                    || !session_owns_record(state, session_id, &child_snap)
                    || crate::profiles::normalize(child_snap.profile.as_deref()) != current_norm
                {
                    continue;
                }
                let Some(child_thread) = child_snap.thread.or(child_snap.seed) else {
                    continue;
                };
                let child_tpl = child.agy_launch.clone().unwrap_or_else(|| template.clone());
                let mut child_args = child_tpl.base_args;
                child_args.extend(["--resume".into(), child_thread]);
                let child_pid = child_snap.pid;
                let c_cols = child.columns.load(Ordering::Relaxed);
                let c_rows = child.rows.load(Ordering::Relaxed);
                if archive_one(state, &child_snap.id).is_ok() {
                    if let Some(pid) = child_pid {
                        wait_for_exit(pid, Duration::from_secs(5));
                    }
                    let _ = launch_session_with_policy(
                        state,
                        child_snap.id,
                        "agy".into(),
                        child_snap.path,
                        child_snap.label,
                        false,
                        child_tpl.executable,
                        child_args,
                        child_tpl.environment,
                        child_snap.created_at,
                        c_cols,
                        c_rows,
                        child_snap.parent,
                        child_snap.powers,
                        child_snap.first_prompt,
                        Some(next_name.clone()),
                        Some(false),
                    );
                }
            }
        }

        if resume_with_continue {
            queue_continue_after_failover(state, session_id);
        }
        eprintln!(
            "muxloomd switched drained Agy session {session_id} from {current_display} to \
             {next_name} and queued continue"
        );
        Ok(())
    }

    /// A live session running in profile `name`, if any.
    fn live_profile_holder(state: &DaemonState, name: &str) -> Option<String> {
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(|session| session.snapshot())
            .find(|record| {
                !record.dead && !record.archived && record.profile.as_deref() == Some(name)
            })
            .map(|record| record.id)
    }

    /// Update stopped or archived session records pointing at `from` so a later
    /// resume opens them in the renamed profile `to`.
    fn rename_profile_on_stopped_records(state: &DaemonState, from: &str, to: &str) {
        let stopped: Vec<Arc<ManagedSession>> = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter(|session| session.stopped())
            .map(Arc::clone)
            .collect();
        for session in stopped {
            let updated = {
                let mut metadata = session
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if metadata.profile.as_deref() == Some(from) {
                    metadata.profile = Some(to.to_string());
                    true
                } else {
                    false
                }
            };
            if updated {
                let _ = session.persist_metadata();
            }
        }
        let persisted: Vec<Arc<PersistedSession>> = state
            .persisted_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Arc::clone)
            .collect();
        for session in persisted {
            let next = {
                let mut metadata = session
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if metadata.profile.as_deref() == Some(from) {
                    metadata.profile = Some(to.to_string());
                    Some(metadata.clone())
                } else {
                    None
                }
            };
            if let Some(metadata) = next {
                let _ = session.persist(&metadata);
            }
        }
    }

    /// Wait, a bounded while, for a process to be gone.
    fn wait_for_exit(pid: u32, limit: Duration) {
        let deadline = Instant::now() + limit;
        while process_alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn resume_in_place(state: &DaemonState, session_id: &str) -> Result<Option<DaemonSession>> {
        // Launches are serialized by the caller's client gate, so the two
        // indexes cannot shift under this between look and take.
        let ended = {
            let live = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match live.get(session_id) {
                Some(session) => {
                    let snapshot = session.snapshot();
                    if snapshot.temporary {
                        bail!("daemon session already exists: {session_id}");
                    }
                    if !snapshot.archived && !snapshot.dead {
                        bail!(
                            "session {session_id} is still live; refusing to resume over a \
                             running session - archive it first"
                        );
                    }
                    // Archived or ended with the keeper already gone: the map
                    // entry only stood where an archive retirement would have
                    // retired it, and the launch reclaims the slot by writing
                    // the live session over it at the end. Left in place until
                    // then, because a launch that fails on the way there is a
                    // record that has to still be here afterwards, and this is
                    // the only copy of it there is.
                    Some(snapshot)
                }
                None => None,
            }
        };
        let (record, from_archive) = match ended {
            Some(record) => (record, false),
            None => {
                let filed = state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(session_id)
                    .map(|entry| entry.snapshot());
                let Some(snapshot) = filed else {
                    return Ok(None);
                };
                // The rule the running index is judged by, asked here too:
                // retired, or ended and never retired, is a number its own
                // conversation can come back on. It used to take the archive
                // flag alone, which quietly meant every session that simply
                // ended stopped being revivable the moment a daemon restarted
                // and read it back off the disk - the same number, refused
                // for the same conversation, on the strength of nothing but
                // which index it was sitting in. Nothing in this one has a
                // keeper: a record with a socket still beside it is left to
                // adoption rather than read in here.
                if !snapshot.archived && !snapshot.dead {
                    bail!("daemon session already exists: {session_id}");
                }
                (snapshot, true)
            }
        };
        // Asked of the record wherever it was found. A restart is where this
        // is easiest to lose: the record a conversation moved away from is
        // read back off the disk with the move still written on it, and
        // reviving it there would put one conversation in two places.
        if let Some(successor) = resumed_successor(state, &record) {
            bail!(
                "session {session_id} was already resumed as {successor}, which is still \
                 live; talk to it instead of resuming twice"
            );
        }
        if from_archive {
            // Taken only now the record is the launch's to have: a refusal
            // above has to leave the index as it found it, and nothing is
            // watching to put a record back until the launch arms its
            // rollback.
            state
                .persisted_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(session_id);
        }
        Ok(Some(record))
    }

    fn normalize_daemon_path(path: &str) -> String {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() && path.starts_with('/') {
            "/".into()
        } else {
            trimmed.to_string()
        }
    }

    fn expand_home_path(path: &str) -> String {
        if path == "~" {
            crate::config::home_dir_option()
                .unwrap_or_else(|| PathBuf::from("."))
                .to_string_lossy()
                .into_owned()
        } else if let Some(rest) = path.strip_prefix("~/") {
            crate::config::home_dir_option()
                .map(|home| home.join(rest).to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string())
        } else {
            path.to_string()
        }
    }

    fn live_native_holder(
        state: &DaemonState,
        kind: &str,
        path: &str,
        seed: Option<&str>,
    ) -> Option<String> {
        let wanted = seed?;
        let normalized = normalize_daemon_path(path);
        let live = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Arc::clone)
            .collect::<Vec<_>>();
        live.into_iter().find_map(|session| {
            if session.stopped() {
                return None;
            }
            let metadata = session
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let matches_thread = metadata.thread.as_deref() == Some(wanted)
                || metadata.seed.as_deref() == Some(wanted);
            (metadata.kind == kind
                && normalize_daemon_path(&metadata.path) == normalized
                && matches_thread)
                .then(|| metadata.id.clone())
        })
    }

    fn caller_is_restricted(state: &DaemonState, caller_id: &str) -> bool {
        let live = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(caller_id)
            .map(Arc::clone);
        if let Some(session) = live {
            let metadata = session
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            return metadata.parent.is_some()
                || metadata
                    .powers
                    .as_ref()
                    .is_some_and(|powers| !powers.is_whole());
        }
        let persisted = state
            .persisted_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(caller_id)
            .map(Arc::clone);
        if let Some(entry) = persisted {
            let metadata = entry
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            return metadata.parent.is_some()
                || metadata
                    .powers
                    .as_ref()
                    .is_some_and(|powers| !powers.is_whole());
        }
        false
    }

    fn session_owns_record(state: &DaemonState, owner_id: &str, candidate: &DaemonSession) -> bool {
        if candidate.id == owner_id {
            return true;
        }
        let mut visited = std::collections::BTreeSet::new();
        visited.insert(candidate.id.clone());
        let mut current = candidate.parent.clone();
        for _ in 0..16 {
            let Some(parent_id) = current else {
                return false;
            };
            if parent_id == owner_id {
                return true;
            }
            if !visited.insert(parent_id.clone()) {
                return false;
            }
            let live = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&parent_id)
                .map(Arc::clone);
            if let Some(session) = live {
                current = session
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .parent
                    .clone();
                continue;
            }
            let persisted = state
                .persisted_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&parent_id)
                .map(Arc::clone);
            if let Some(entry) = persisted {
                current = entry
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .parent
                    .clone();
                continue;
            }
            return false;
        }
        false
    }

    /// The stopped record a new-id launch reopens: same runtime, same
    /// folder, and the command line names the very conversation the record
    /// was matched to - or, never matched, the one its own launch was told to
    /// reopen. Deliberately narrow: without that seed to agree on, a kind and
    /// a folder are not evidence that two sessions are one conversation.
    fn archived_resume_match(
        state: &DaemonState,
        kind: &str,
        path: &str,
        seed: Option<&str>,
    ) -> Option<DaemonSession> {
        let wanted = seed?;
        let normalized = normalize_daemon_path(path);
        // Which sessions there are is taken under the locks; what each of them
        // is is read after letting them go. A live session's snapshot draws its
        // screen, and the map it is held in is the one every other request goes
        // through to find a session at all.
        let live = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Arc::clone)
            .collect::<Vec<_>>();
        let persisted = state
            .persisted_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Arc::clone)
            .collect::<Vec<_>>();
        live.iter()
            // Asked of the flags before a snapshot is taken, because the test
            // just below throws out every session that is still running and
            // running is what most of them are -- so this was laying out the
            // screen of every session on the machine, on every resume, to
            // discard all but the few that had stopped.
            .filter(|session| session.stopped())
            .map(|session| session.snapshot())
            .chain(persisted.iter().map(|entry| entry.snapshot()))
            // Stopped, however it stopped. What must never be matched is a
            // session still running - reopening one would repoint its fleet
            // onto a second number while the first still answers - and being
            // retired is not the only way to have stopped. An agent whose
            // turn ended, or a child the daemon found gone when it came back,
            // is a record nobody archived and a conversation just as over,
            // and skipping those is what left a reopen minting a fresh number
            // with the old one's fleet still hanging off it.
            .filter(|record| record.archived || record.dead)
            .filter(|record| {
                record.kind == kind && normalize_daemon_path(&record.path) == normalized
            })
            .filter(|record| {
                record.thread.as_deref() == Some(wanted) || record.seed.as_deref() == Some(wanted)
            })
            .max_by(|left, right| {
                (left.created_at, left.id.as_str()).cmp(&(right.created_at, right.id.as_str()))
            })
    }

    /// The live session an archived record's conversation already moved to,
    /// if any: resuming a record whose successor still runs would put one
    /// conversation in two places at once. Walks multi-hop `resumed_to` chains.
    fn resumed_successor(state: &DaemonState, record: &DaemonSession) -> Option<String> {
        let mut visited = std::collections::BTreeSet::new();
        visited.insert(record.id.clone());
        let mut current = record.resumed_to.clone();
        for _ in 0..16 {
            let successor = current?;
            if !visited.insert(successor.clone()) {
                return None;
            }
            // Lifted out from under the lock rather than read through it. That
            // map is how every request on the daemon finds a session at all, so
            // what is done while holding it is done in front of all of them.
            let live_entry = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&successor)
                .map(Arc::clone);
            if let Some(session) = live_entry {
                if !session.stopped() {
                    return Some(successor);
                }
                current = session
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .resumed_to
                    .clone();
                continue;
            }
            let persisted_entry = state
                .persisted_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&successor)
                .map(Arc::clone);
            if let Some(entry) = persisted_entry {
                current = entry
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .resumed_to
                    .clone();
                continue;
            }
            return None;
        }
        None
    }

    /// Record on the retired side where its conversation moved to, in both
    /// places it can rest: the archived index and an ended entry still held
    /// live until the next daemon retires it.
    fn mark_resumed_to(state: &DaemonState, previous_id: &str, successor: &str) {
        let entry = state
            .persisted_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(previous_id)
            .map(Arc::clone);
        if let Some(entry) = entry {
            let record = {
                let mut metadata = entry
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                metadata.resumed_to = Some(successor.to_string());
                metadata.clone()
            };
            if let Err(error) = entry.persist(&record) {
                eprintln!("muxloomd could not record a resume alias on {previous_id}: {error:#}");
            }
        }
        // Found under the map lock, written to with it let go: persisting a
        // session draws its screen and syncs a file to disk, and the map is
        // what every other request has to go through to reach any session.
        let session = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(previous_id)
            .map(Arc::clone);
        if let Some(session) = session {
            session
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .resumed_to = Some(successor.to_string());
            let _ = session.persist_metadata();
        }
    }

    /// Point every child still naming a retired master at its successor,
    /// live and archived alike, and persist each rewrite. The parent link is
    /// the fleet's only spine - fleet listings, alerts, and the next resume's
    /// subtree all read it - so leaving it on a dead id is how a resumed
    /// master came back to an empty fleet.
    fn reparent_children(state: &DaemonState, previous_id: &str, successor: &str) -> usize {
        let mut moved = 0;
        // Every rewrite below draws a screen and syncs a file to disk, and a
        // master coming back can have a whole subtree under it. Doing that with
        // the session map in hand shuts the daemon for as long as it takes:
        // nothing else can so much as find a session to type into. So the map
        // is only held long enough to say who is in it.
        let live = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Arc::clone)
            .collect::<Vec<_>>();
        for session in &live {
            if session.session_id() == successor {
                continue;
            }
            let reparented = {
                let mut metadata = session
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if metadata.parent.as_deref() == Some(previous_id) {
                    metadata.parent = Some(successor.to_string());
                    true
                } else {
                    false
                }
            };
            if reparented {
                let _ = session.persist_metadata();
                moved += 1;
            }
        }
        let persisted = state
            .persisted_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Arc::clone)
            .collect::<Vec<_>>();
        for entry in &persisted {
            if entry.snapshot().id == successor {
                continue;
            }
            let record = {
                let mut metadata = entry
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if metadata.parent.as_deref() == Some(previous_id) {
                    metadata.parent = Some(successor.to_string());
                    Some(metadata.clone())
                } else {
                    None
                }
            };
            if let Some(record) = record {
                if let Err(error) = entry.persist(&record) {
                    eprintln!("muxloomd could not repoint a child of {previous_id}: {error:#}");
                }
                moved += 1;
            }
        }
        moved
    }

    /// Whether a fleet is being put down for the day or destroyed for good.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Closing {
        Archive,
        Delete,
    }

    /// Close everything started under `root_id` the same way `root_id` itself
    /// has just been closed, deepest first.
    ///
    /// A subagent is work its master handed out. When the master goes the
    /// child has nobody left to report to and nobody reading what it says, and
    /// left running it goes on spending a model on a question whose answer is
    /// now addressed to a session that no longer exists. So closing a master
    /// closes its fleet, however many levels deep it goes.
    ///
    /// A child on another machine is another daemon's to close: only the ids
    /// this one holds are here to be walked. A child that will not close is
    /// reported and stepped over, because the master is already gone and
    /// stopping half way through would leave more behind than going on does.
    fn close_fleet_below(state: &DaemonState, root_id: &str, how: Closing) {
        for child in fleet_below(state, root_id) {
            // Nothing is kept of a temporary chat, so there is no archive for
            // one to move into. Asked for by hand that is refused and the
            // caller is told to delete it instead; but a scratch session under
            // a master that is going down cannot be left running for want of a
            // record to keep.
            let closed = if how == Closing::Delete || is_temporary_session_id(&child) {
                delete_one(state, &child)
            } else {
                archive_one(state, &child)
            };
            if let Err(error) = closed {
                eprintln!("muxloomd could not close {child} under {root_id}: {error:#}");
            }
        }
    }

    /// Everything hanging off `root_id` by its recorded parent link, deepest
    /// first, so a fleet comes down leaves before trunk and no child is left
    /// naming a master that is already gone.
    ///
    /// Both maps are read: an archived session in the middle of a chain still
    /// has live subagents under it, and skipping the archive would strand
    /// them. `seen` bounds a link that somehow points back up its own chain.
    fn fleet_below(state: &DaemonState, root_id: &str) -> Vec<String> {
        let mut parentage: Vec<(String, Option<String>)> = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(|session| session.parentage())
            .collect();
        parentage.extend(
            state
                .persisted_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .values()
                .map(|session| session.parentage()),
        );
        fleet_under(&parentage, root_id)
    }

    /// The walk itself, over nothing but a list of `(session, its parent)`.
    ///
    /// Deepest generation first, and each generation in id order, so a fleet
    /// comes down leaves before trunk and the same fleet always comes down in
    /// the same order. `seen` bounds a chain that points back up itself, which
    /// a rewritten parent link can leave behind; the root is seen from the
    /// start, so a link pointing at it closes the loop instead of repeating it.
    fn fleet_under(parentage: &[(String, Option<String>)], root_id: &str) -> Vec<String> {
        let mut generations: Vec<Vec<String>> = Vec::new();
        let mut seen = BTreeSet::from([root_id.to_string()]);
        let mut frontier = vec![root_id.to_string()];
        while !frontier.is_empty() {
            let mut next: Vec<String> = parentage
                .iter()
                .filter(|(id, parent)| {
                    !seen.contains(id)
                        && parent
                            .as_deref()
                            .is_some_and(|parent| frontier.iter().any(|held| held == parent))
                })
                .map(|(id, _)| id.clone())
                .collect();
            next.sort();
            next.dedup();
            if next.is_empty() {
                break;
            }
            for id in &next {
                seen.insert(id.clone());
            }
            generations.push(next.clone());
            frontier = next;
        }
        generations.into_iter().rev().flatten().collect()
    }

    /// Put one session down: stopped, kept, and listed under Archived.
    fn archive_one(state: &DaemonState, session_id: &str) -> Result<()> {
        if let Ok(session) = daemon_session(state, session_id) {
            session.archive()
        } else {
            persisted_session(state, session_id)?.archive()
        }
    }

    /// Destroy one session: stop whatever is running and drop its history and
    /// its record for good.
    fn delete_one(state: &DaemonState, session_id: &str) -> Result<()> {
        let live = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
        if let Some(session) = live {
            session.stop()?;
            let _ = fs::remove_file(&session.history_path);
            // Not a plain remove: a round that took this handle before the map
            // lost it can still be about to write the record, and a write that
            // lands after the delete brings the session back for every daemon
            // that starts afterwards.
            session.discard();
        } else {
            let session = state
                .persisted_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(session_id)
                .with_context(|| format!("unknown daemon session {session_id}"))?;
            let _ = fs::remove_file(&session.history_path);
            session.discard();
        }
        remove_scratch_dir(&state.paths, session_id);
        Ok(())
    }

    /// The tail of the first `prefix` bytes of a history file, bounded by
    /// `limit` and resynced onto a clean escape/UTF-8 boundary, paired with a
    /// newline-free ANSI mode seed capturing all DEC private modes (`?1049h`,
    /// mouse reporting, bracketed paste, focus, alternate scroll, wrap) from
    /// `0 .. start` when `prefix > limit`.
    fn history_replay_with_modes(
        path: &Path,
        prefix: u64,
        limit: u64,
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        if prefix == 0 {
            return None;
        }
        let mut file = File::open(path).ok()?;
        let raw_start = prefix.saturating_sub(limit);
        let start = resync_offset(&mut file, raw_start, prefix).unwrap_or(raw_start);
        let mode_seed = if start > 0 {
            file.seek(SeekFrom::Start(0)).ok()?;
            scan_terminal_modes(BufReader::new(&mut file).take(start))
                .ok()
                .map(|modes| modes.to_ansi_seed())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = vec![0u8; (prefix - start) as usize];
        read_fully(&mut file, &mut bytes).ok()?;
        Some((mode_seed, bytes))
    }

    /// Relay keeper frames into the session until the keeper goes away. The
    /// keeper appends history itself, so output here only feeds the screen and
    /// the attached subscribers.
    fn spawn_session_reader(
        state: &Arc<DaemonState>,
        session: Arc<ManagedSession>,
        mut stream: UnixStream,
    ) {
        let state = Arc::clone(state);
        thread::spawn(move || {
            let watched = session.session_id();
            let exited = loop {
                match keeper::read_frame(&mut stream) {
                    Ok(Some((keeper::frame::DATA, payload))) => {
                        session.last_output.store(now_ms(), Ordering::Relaxed);
                        let seq = session.record_output(&payload);
                        session.broadcast(seq, &payload);
                        // Every byte this session produces passes here, so a
                        // daemon nobody armed pays one relaxed load for it.
                        if state.armed.load(Ordering::Relaxed) > 0 {
                            fire_triggers(&state, &session, &watched);
                        }
                    }
                    Ok(Some((keeper::frame::EXITED, _))) => break true,
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break false,
                }
            };
            // A deleted session was already removed from the map with its
            // files; recording its death would recreate the metadata.
            let still_tracked = {
                let sessions = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                sessions
                    .get(&session.session_id())
                    .is_some_and(|tracked| Arc::ptr_eq(tracked, &session))
            };
            if !exited
                && (state.draining.load(Ordering::Acquire)
                    || state.shutdown.load(Ordering::Acquire))
            {
                // The keeper stream ended without an EXITED frame while this
                // daemon is draining or shutting down: a newer generation
                // adopted the keeper. Leave both normal and temporary sessions
                // untouched so the new daemon keeps the live scratch dir,
                // metadata, and triggers intact.
                return;
            }
            if session.temporary() {
                // The files go before the map entry. Leaving the session in the
                // map a moment longer costs nothing, while dropping it first
                // publishes a gone session whose record is still on disk — and
                // whatever looks next, a scan or a restarting daemon, would
                // find a temporary session that was supposed to leave nothing.
                let _ = fs::remove_file(&session.history_path);
                session.discard();
                remove_scratch_dir(&state.paths, &session.session_id());
                if still_tracked {
                    state
                        .sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&session.session_id());
                }
                state.drop_triggers_for(&watched);
                session.send_quit();
                return;
            }
            if exited {
                if still_tracked {
                    session.mark_dead();
                }
                state.drop_triggers_for(&watched);
                session.send_quit();
                return;
            }
            // The stream ended without an exit: the keeper crashed, or a newer
            // daemon adopted the session out from under a draining one. Only
            // the crash is a death — a drain leaves the record alone for the
            // generation that took over, and so do the triggers armed on it.
            if still_tracked
                && !state.draining.load(Ordering::Acquire)
                && !state.shutdown.load(Ordering::Acquire)
            {
                session.mark_dead();
                state.drop_triggers_for(&watched);
            }
        });
    }

    /// Launch the keeper for a session and greet it. Tests run the identical
    /// keeper loop on a thread instead of spawning the binary.
    fn start_keeper(
        state: &DaemonState,
        spec: &keeper::KeeperSpec,
    ) -> Result<(UnixStream, keeper::KeeperStatus)> {
        match state.keeper_mode {
            KeeperMode::InProcess => {
                let listener = keeper::bind_socket(&spec.socket_path)?;
                let spec = spec.clone();
                thread::spawn(move || {
                    if let Err(error) = keeper::run(spec, listener) {
                        eprintln!("muxloomd in-process keeper failed: {error:#}");
                    }
                });
            }
            KeeperMode::Process => spawn_keeper_process(state, spec)?,
        }
        connect_keeper(&spec.socket_path, Duration::from_secs(5)).map_err(|error| {
            // A keeper that dies on its way up says why on its own stderr and
            // nowhere else: the socket it would have explained itself over is
            // exactly what it never reached. Left out, the launch failure
            // surfaces as "muxloomd was unavailable" and blames the daemon for
            // whatever the keeper actually hit.
            match keeper_log_tail(&state.paths, &spec.session_id) {
                Some(tail) => anyhow!("{error:#}; the keeper's own log says: {tail}"),
                None => error,
            }
        })
    }

    /// The last few lines a keeper wrote before it gave up, bounded so a log
    /// that grew is still cheap to look at and a notice stays one line.
    fn keeper_log_tail(paths: &DaemonPaths, session_id: &str) -> Option<String> {
        const WINDOW: u64 = 8 * 1024;
        const LIMIT: usize = 300;
        let path = paths.keepers.join(format!("{session_id}.log"));
        let text = String::from_utf8_lossy(&history_tail(&path, WINDOW)?).into_owned();
        let tail: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .rev()
            .take(3)
            .collect();
        if tail.is_empty() {
            return None;
        }
        let mut joined = tail.into_iter().rev().collect::<Vec<_>>().join("; ");
        if joined.chars().count() > LIMIT {
            joined = joined.chars().take(LIMIT).collect::<String>() + "…";
        }
        Some(joined)
    }

    /// The binary this daemon starts its keepers from.
    ///
    /// Not, in the end, the path it was executed from. A keeper may have to be
    /// started long after a package manager has moved, replaced or deleted
    /// that file — an upgrade in the middle of a working day is exactly when
    /// that happens — and what a process reports as its own path outlives the
    /// file itself. The spawn then fails with "no such file", every launch
    /// from then on quietly falls back to legacy tmux, and the daemon looks
    /// healthy the whole time. So a serving daemon takes a copy of itself
    /// while it still can, and starts its keepers from that.
    ///
    /// It has to be a copy of *this* build. A keeper speaks its daemon's
    /// protocol, so reaching for whichever muxloomd happens to be installed
    /// now would trade a launch that fails loudly for one that misbehaves.
    fn keeper_executable_for(paths: &DaemonPaths, keeper_mode: KeeperMode) -> PathBuf {
        let running = std::env::current_exe().unwrap_or_default();
        if keeper_mode != KeeperMode::Process {
            return running;
        }
        match stash_executable(paths, &running) {
            Ok(stashed) => stashed,
            Err(error) => {
                eprintln!(
                    "muxloomd could not keep a copy of itself, so its sessions depend on {} staying where it is: {error:#}",
                    running.display()
                );
                running
            }
        }
    }

    /// Put a copy of `running` in the state directory and forget every copy
    /// that is not it.
    ///
    /// The name is the generation, which ends in the running file's own size
    /// and write time, so a rebuilt working tree is never mistaken for a copy
    /// already taken. Discarding the others is safe while their keepers run: a
    /// running process holds its file open, and on unix that is all it needs.
    fn stash_executable(paths: &DaemonPaths, running: &Path) -> Result<PathBuf> {
        // Read before copying: an unreadable executable is worth saying so
        // about here, rather than failing halfway through the copy below.
        fs::metadata(running).with_context(|| format!("cannot read {}", running.display()))?;
        let name = format!("muxloomd-{}", slugged(&current_generation()));
        let stashed = paths.bin.join(&name);
        if !stashed.exists() {
            // Whole or not at all: a copy interrupted halfway is a file that
            // exists, has the right name, and cannot be executed.
            let pending = paths.bin.join(format!("{name}.{}", std::process::id()));
            let copied = fs::copy(running, &pending)
                .with_context(|| format!("failed to copy {}", running.display()))
                .and_then(|_| {
                    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700))
                        .context("failed to make the copy executable")
                })
                .and_then(|()| fs::rename(&pending, &stashed).context("failed to put the copy in"));
            if let Err(error) = copied {
                let _ = fs::remove_file(&pending);
                return Err(error);
            }
        }
        if let Ok(entries) = fs::read_dir(&paths.bin) {
            for entry in entries.flatten() {
                if entry.file_name() != name.as_str() {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(stashed)
    }

    /// A string turned into one that can be a file name.
    fn slugged(text: &str) -> String {
        text.chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '-'
                }
            })
            .collect()
    }

    /// Variables that say which session the process holding them belongs to,
    /// set by muxloom or by an agent runtime for its own children. A daemon
    /// inherits the environment of whoever started it, and a daemon started
    /// from inside an agent — an agent restarting it from its shell — passed
    /// that agent's identity to every session it launched: Claude Code read
    /// `CLAUDE_CODE_SESSION_ID` and `CLAUDE_CODE_CHILD_SESSION` as being a
    /// child of the agent that ran the command, kept no transcript of its own,
    /// and so could never be matched, backed up, or resumed; and a session a
    /// person launched took a parent and limits from muxloom's own variables
    /// wherever the launch did not set them. What a person configured for
    /// themselves (`ANTHROPIC_BASE_URL`, `CLAUDE_CODE_DISABLE_…`) is not here.
    pub(crate) const INHERITED_SESSION_VARIABLES: &[&str] = &[
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_MESSAGING_TOKEN",
        "CLAUDE_CODE_EXECPATH",
        "CLAUDE_PID",
        "CLAUDE_EFFORT",
        "CODEX_SANDBOX",
        "CODEX_SANDBOX_NETWORK_DISABLED",
    ];

    /// Take another session's identity out of what `command` will inherit:
    /// the runtimes' own ([`INHERITED_SESSION_VARIABLES`]) and muxloom's
    /// ([`crate::permissions::SESSION_ENVIRONMENT`]). A launch sets muxloom's
    /// afresh for the session it starts.
    pub(crate) fn scrub_inherited_session(command: &mut Command) {
        for name in INHERITED_SESSION_VARIABLES
            .iter()
            .chain(crate::permissions::SESSION_ENVIRONMENT)
        {
            command.env_remove(name);
        }
    }

    /// Spawn the detached `muxloomd keeper` that owns one session. The spec
    /// travels over stdin so environment values never appear in `ps`.
    fn spawn_keeper_process(state: &DaemonState, spec: &keeper::KeeperSpec) -> Result<()> {
        let executable = state.keeper_executable.clone();
        let log = open_log(&state.paths.keepers.join(format!("{}.log", spec.session_id)))?;
        let error_log = log.try_clone()?;
        let mut command = Command::new(executable);
        // The keeper hands its own environment on to the session, so this is
        // the one place every launch passes through, whoever started the
        // daemon.
        scrub_inherited_session(&mut command);
        command
            .arg("keeper")
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(error_log));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .context("failed to start the session keeper")?;
        let mut stdin = child.stdin.take().context("keeper has no stdin")?;
        let spec_line = serde_json::to_string(spec).context("failed to encode the keeper spec")?;
        stdin
            .write_all(spec_line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .context("failed to hand the keeper its spec")?;
        drop(stdin);
        // Reap the keeper whenever it exits so it never lingers as a zombie of
        // a long-lived daemon.
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    /// Canonicalize `path` when doing so produces a strictly shorter path.
    ///
    /// Symlinked profile homes (e.g. `<real>/.local/state/muxloom/profiles/<name>/.local/state/muxloom`)
    /// collapse back to `<real>/.local/state/muxloom`, keeping Unix socket paths
    /// safely below macOS's 104-byte `sockaddr_un.sun_path` ceiling, while
    /// leaving already-short paths like `/tmp/...` untouched (where `/private/tmp/...`
    /// would be longer).
    fn shorter_canonical_path(path: &Path) -> PathBuf {
        match fs::canonicalize(path) {
            Ok(canonical) if canonical.as_os_str().len() < path.as_os_str().len() => canonical,
            _ => path.to_path_buf(),
        }
    }

    /// Resolve a socket path's parent directory if canonicalizing it makes the
    /// path strictly shorter, avoiding `sockaddr_un` length overflows through
    /// symlinked directories.
    fn shorter_socket_path(socket_path: &Path) -> PathBuf {
        let (Some(parent), Some(file_name)) = (socket_path.parent(), socket_path.file_name())
        else {
            return socket_path.to_path_buf();
        };
        let short_parent = shorter_canonical_path(parent);
        if short_parent != parent {
            short_parent.join(file_name)
        } else {
            socket_path.to_path_buf()
        }
    }

    /// Whether a `connect_keeper` error proves no keeper is listening on the
    /// socket (as opposed to a transport/path error such as `SUN_LEN` overflow,
    /// permission denial, or timeout where the keeper may still be alive).
    fn keeper_connect_error_means_gone(error: &anyhow::Error) -> bool {
        error.downcast_ref::<io::Error>().is_some_and(|io_error| {
            matches!(
                io_error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            )
        })
    }

    /// Connect to a keeper socket and read its greeting.
    fn connect_keeper(
        socket_path: &Path,
        patience: Duration,
    ) -> Result<(UnixStream, keeper::KeeperStatus)> {
        let target = shorter_socket_path(socket_path);
        let deadline = Instant::now() + patience;
        let mut stream = loop {
            match UnixStream::connect(&target) {
                Ok(stream) => break stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    return Err(error).with_context(|| {
                        format!("keeper socket unreachable at {}", target.display())
                    });
                }
                Err(error) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                    let _ = error;
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("keeper never answered at {}", target.display()));
                }
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let status = keeper::read_greeting(&mut stream)?;
        stream.set_read_timeout(None)?;
        Ok((stream, status))
    }

    /// Adopt every session whose keeper outlived the previous daemon, and
    /// retire the ones whose keeper is gone. Runs before the socket serves
    /// clients so the first ListSessions already sees the adopted sessions.
    /// Socket filenames are digests, so the walk goes record → socket; a
    /// socket no record accounts for is dismissed rather than left running.
    fn adopt_keeper_sessions(state: &Arc<DaemonState>) {
        let mut accounted: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(&state.paths.sessions) {
            for entry in entries.flatten() {
                let metadata_path = entry.path();
                if metadata_path.extension().and_then(|value| value.to_str()) != Some("json") {
                    continue;
                }
                let Some(id) = metadata_path
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if validate_session_id(&id).is_err()
                    || state
                        .sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .contains_key(&id)
                {
                    continue;
                }
                let socket_path = keeper::socket_path_for(&state.paths.keepers, &id);
                if !socket_path.exists() {
                    continue;
                }
                accounted.push(socket_path.clone());
                match adopt_keeper_session(state, &id, &socket_path) {
                    Ok(true) => eprintln!("muxloomd adopted running session {id}"),
                    Ok(false) => {
                        eprintln!("muxloomd retired session {id}; its keeper had finished")
                    }
                    Err(error) => eprintln!("muxloomd could not adopt session {id}: {error:#}"),
                }
            }
        }
        if let Ok(entries) = fs::read_dir(&state.paths.keepers) {
            for entry in entries.flatten() {
                let socket_path = entry.path();
                if socket_path.extension().and_then(|value| value.to_str()) != Some("sock")
                    || accounted.contains(&socket_path)
                {
                    continue;
                }
                dismiss_orphan_keeper(&socket_path);
            }
        }
    }

    /// End a keeper no session record accounts for. Without a record the
    /// session cannot be served or archived, and a keeper left running would
    /// hold its child forever.
    fn dismiss_orphan_keeper(socket_path: &Path) {
        let (mut stream, status) = match connect_keeper(socket_path, Duration::from_millis(300)) {
            Ok(connected) => connected,
            Err(error) => {
                if keeper_connect_error_means_gone(&error) {
                    let _ = fs::remove_file(socket_path);
                } else {
                    eprintln!(
                        "muxloomd could not reach orphan keeper socket {}; leaving it intact: {error:#}",
                        socket_path.display()
                    );
                }
                return;
            }
        };
        eprintln!(
            "muxloomd dismissing the keeper of unrecorded session {}",
            status.session_id
        );
        if status.alive {
            let _ = keeper::write_frame(&mut stream, keeper::frame::KILL, &[]);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            while let Ok(Some((kind, _))) = keeper::read_frame(&mut stream) {
                if kind == keeper::frame::EXITED {
                    break;
                }
            }
        }
        let _ = keeper::write_frame(&mut stream, keeper::frame::QUIT, &[]);
    }

    /// The record a live keeper deserves when the one on disk cannot be read
    /// at all.
    ///
    /// `persist_session_metadata` writes a record beside itself and renames it
    /// over itself, so a power cut can publish the rename without the bytes it
    /// was publishing. What is left is the id — which still says the kind and
    /// the creation time — and the keeper's greeting, which says the child and
    /// its pid. That is enough to serve the session again instead of leaving a
    /// running agent with no row to attach to, archive, or kill.
    ///
    /// The unreadable bytes are copied aside, never moved: until the fresh
    /// record is written the original file is what keeps the next generation's
    /// dismissal sweep from taking this keeper for one no record accounts for.
    /// A copy that fails for want of room leaves it standing, which is also
    /// the safe way round.
    fn recover_unreadable_session(
        id: &str,
        metadata_path: &Path,
        status: &keeper::KeeperStatus,
        error: &anyhow::Error,
    ) -> DaemonSession {
        let kept = metadata_path.with_extension("json.corrupt");
        match fs::copy(metadata_path, &kept) {
            Ok(_) => eprintln!(
                "muxloomd kept the unreadable record {} as {}",
                metadata_path.display(),
                kept.display()
            ),
            Err(copy_error) => eprintln!(
                "muxloomd could not keep the unreadable record {}: {copy_error}",
                metadata_path.display()
            ),
        }
        eprintln!("muxloomd recovered live session {id} from an unreadable record: {error:#}");
        // An id that does not even name a kind still names a live child;
        // `terminal` is the least a session can be when the record that said
        // what it was has gone, and now is when this generation can first say
        // it saw it.
        let (kind, created_at, temporary) = session_origin_from_id(id)
            .unwrap_or_else(|| (AgentKind::Terminal, now_secs(), is_temporary_session_id(id)));
        DaemonSession {
            id: id.to_string(),
            kind: kind.as_str().into(),
            // The folder the session ran in lived only in the lost record.
            path: String::new(),
            label: "recovered session".into(),
            temporary,
            created_at,
            // A live session has no ending to record. Whether it is alive at
            // all is the keeper's to say, and adoption settles the rest of
            // its status from the greeting.
            archived_at: None,
            pid: status.child_pid,
            dead: false,
            archived: false,
            recap: None,
            // The conversation it was having, what opened it, its prompt box,
            // and who started it were all in the record that went unreadable.
            title: None,
            thread: None,
            seed: None,
            first_prompt: None,
            working: false,
            needs_attention: false,
            attention_reason: None,
            composer: None,
            parent: None,
            powers: None,
            resumed_from: None,
            resumed_to: None,
            used_at: None,
            profile: None,
            profile_auto: false,
            task_root: None,
            role: None,
            parent_machine: None,
        }
    }

    /// Adopt one keeper-owned session; `Ok(true)` means it is live again under
    /// this daemon, `Ok(false)` that it was retired into the archive.
    fn adopt_keeper_session(
        state: &Arc<DaemonState>,
        id: &str,
        socket_path: &Path,
    ) -> Result<bool> {
        let metadata_path = state.paths.sessions.join(format!("{id}.json"));
        let history_path = state.paths.history.join(format!("{id}.ansi"));
        let (stream, status) = match connect_keeper(socket_path, Duration::from_millis(500)) {
            Ok(connected) => connected,
            Err(error) if keeper_connect_error_means_gone(&error) => {
                // The keeper is gone and left its socket behind. Retire the
                // record the way an interrupted daemon's sessions are retired.
                let _ = fs::remove_file(socket_path);
                if metadata_path.is_file()
                    && let Ok(Some((id, session))) =
                        load_persisted_session(&state.paths, &metadata_path)
                {
                    state
                        .persisted_sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(id, session);
                }
                return Ok(false);
            }
            Err(error) => {
                // Non-definitive failure (e.g. path too long for sockaddr_un,
                // permission error, or timeout): leave the socket intact so a
                // live keeper is never unlinked and orphaned.
                return Err(error);
            }
        };
        let reading: Result<DaemonSession> = fs::read(&metadata_path)
            .with_context(|| format!("adopted keeper has no metadata {}", metadata_path.display()))
            .and_then(|bytes| {
                serde_json::from_slice(&bytes).with_context(|| {
                    format!(
                        "adopted keeper metadata {} is unreadable",
                        metadata_path.display()
                    )
                })
            });
        // A record that cannot be read at all is not a session to lose. The
        // keeper is alive and its child with it; what the id says and the
        // greeting says are enough to put a row back on the machine.
        let mut metadata = match reading {
            Ok(metadata) => metadata,
            Err(error) => recover_unreadable_session(id, &metadata_path, &status, &error),
        };
        if metadata.id != id {
            // A record that parses can still name another session: a file
            // written under the wrong name, a hand copy, a rewrite that stopped
            // halfway through the id. The keeper is the authority on which
            // session its socket serves — this one answered on a path derived
            // from `id`, and its greeting says so — so when the two agree the
            // record is this session's and only the id inside it is wrong.
            // Correcting it adopts a live child that a bail would leave with no
            // row to attach to, archive, or kill, while the socket it answered
            // on was already marked accounted for.
            if status.session_id != id {
                bail!("metadata id {} does not match {id}", metadata.id);
            }
            eprintln!(
                "muxloomd corrected record {}: it named session {} but its keeper serves {id}",
                metadata_path.display(),
                metadata.id
            );
            metadata.id = id.to_string();
        }
        if !status.alive {
            // The child died while no daemon was listening. The keeper kept
            // the transcript; record the death and dismiss it.
            metadata.dead = true;
            metadata.pid = None;
            metadata.working = false;
            metadata.needs_attention = false;
            metadata.attention_reason = None;
            metadata.archived_at.get_or_insert_with(now_secs);
            persist_session_metadata(&metadata_path, &metadata)?;
            let mut dismiss = stream;
            let _ = keeper::write_frame(&mut dismiss, keeper::frame::QUIT, &[]);
            if let Ok(Some((id, session))) = load_persisted_session(&state.paths, &metadata_path) {
                state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(id, session);
            }
            return Ok(false);
        }
        metadata.dead = false;
        metadata.pid = status.child_pid;
        let archived = metadata.archived;
        let temporary = metadata.temporary;
        let seed = metadata.seed.clone();
        // What the previous generation heard the session open with belongs
        // to this one now: without it a first submission the new daemon never
        // saw would be invented from whatever it types next, and the matcher
        // would check a claim against the wrong words.
        let first_prompt = metadata.first_prompt.clone();
        let columns = status.columns.max(20);
        let rows = status.rows.max(5);
        // Rebuilds the screen, and with it the working/attention
        // classification, from the transcript the keeper kept appending while
        // no daemon was watching. The greeting's byte count bounds the read so
        // nothing streaming in now is doubled. Taken here rather than after
        // the session is built, because how much of the log this hands to the
        // line counter is what the rest of the log has to be measured around.
        let replay = (!temporary)
            .then(|| {
                history_replay_with_modes(
                    &history_path,
                    status.history_bytes,
                    RECENT_OUTPUT_LIMIT as u64,
                )
            })
            .flatten();
        let agy_launch = (metadata.kind.parse::<AgentKind>() == Ok(AgentKind::Agy))
            .then(AgyLaunchTemplate::default_agy);
        let session = Arc::new(ManagedSession {
            metadata: Mutex::new(metadata),
            keeper: Mutex::new(
                stream
                    .try_clone()
                    .context("failed to clone keeper stream")?,
            ),
            // Nothing heard from it yet, and nothing asked of it yet. A screen
            // is evidence of what a session is doing only while something
            // vouches that it is the screen the session has *now*, and that
            // something is having heard it. Which matters most on adoption:
            // there the screen is replayed out of the capture and may be
            // drawing a turn that ended an hour ago, so counting the takeover
            // as the session having just spoken is how every untouched agent
            // on a machine lit up as working at once whenever a new build took
            // over.
            last_output: AtomicU64::new(0),
            last_input: AtomicU64::new(0),
            last_submission: AtomicU64::new(0),
            subscribers: Mutex::new(HashMap::new()),
            resize_lock: Mutex::new(()),
            screen: Mutex::new(vt100::Parser::new(rows, columns, 0)),
            screen_seq: AtomicU64::new(0),
            screen_text: Mutex::new(None),
            inline: Mutex::new(InlineScrollback::with_primary_snapshot()),
            activity: Mutex::new(ActivityTracker::default()),
            draft_watch: Mutex::new(None),
            // Read back out of the metadata, the same as the seed and the
            // claim below: this daemon did not hear the conversation open,
            // and nothing it hears now is the opening, so the recorder is
            // disarmed whatever the metadata held.
            first_prompt: Mutex::new(first_prompt),
            first_prompt_armed: AtomicBool::new(false),
            // The screen below is replayed from a bounded history tail (or is
            // empty for a temporary session): a partial frame for an app that
            // differential-renders, so its first attach forces a repaint.
            screen_rebuilt: AtomicBool::new(true),
            screen_recap: Mutex::new(None),
            screen_settled: AtomicBool::new(false),
            notice: Mutex::new(None),
            // A child that fell onto its question while no daemon was watching
            // gets its edge marked on the first look: no edge is recorded yet,
            // so adoption does not mute the parent's alert.
            alert_pending: AtomicBool::new(false),
            alert_edge: Mutex::new(None),
            // The command line that started this one belongs to a keeper this
            // daemon did not spawn, so both of the things it said - what the
            // launch meant to reopen, and what the last generation matched it
            // to - are read back out of the metadata instead.
            native: Mutex::new(NativeLink {
                seed,
                ..NativeLink::default()
            }),
            // Everything the keeper wrote while no daemon was watching, bar
            // the tail being replayed below - which is to say nearly the whole
            // of a log this generation never saw a byte of.
            inherited_bytes: status
                .history_bytes
                .saturating_sub(replay.as_ref().map_or(0, |(_, bytes)| bytes.len() as u64)),
            inherited_lines: OnceLock::new(),
            history_path,
            metadata_path,
            discarded: Mutex::new(false),
            persisting: Mutex::new(()),
            archived: AtomicBool::new(archived),
            line_count: AtomicUsize::new(0),
            columns: AtomicU16::new(columns),
            rows: AtomicU16::new(rows),
            resize_gen: AtomicU64::new(0),
            live_output_heard: AtomicBool::new(false),
            live_composer_ready: AtomicBool::new(false),
            live_screen: Mutex::new(None),
            manual_stop_latched: AtomicBool::new(false),
            turn_active_since_submit: AtomicBool::new(false),
            drain_handled_seq: AtomicU64::new(0),
            last_drain_failover_ms: AtomicU64::new(0),
            agy_launch,
        });
        if let Some((mode_seed, tail)) = replay {
            if !mode_seed.is_empty() {
                session.record_output_at(&mode_seed, 0);
            }
            session.record_output_at(&tail, 0);
        }
        session.persist_metadata()?;
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.to_string(), Arc::clone(&session));
        spawn_session_reader(state, session, stream);
        Ok(true)
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    /// Seconds since the epoch, the unit a session's own timestamps are kept
    /// in: `created_at` is seconds, so what it is compared against must be.
    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    fn daemon_session(state: &DaemonState, session_id: &str) -> Result<Arc<ManagedSession>> {
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
            .with_context(|| format!("unknown daemon session {session_id}"))
    }

    /// The session at the top of the chain of subagents `session_id` hangs
    /// off: the task it belongs to. A session nobody started is its own task.
    ///
    /// A parent is a bare session id with no machine on it, so a chain that
    /// leaves this machine stops at the last id this daemon can resolve. That
    /// is the right place to stop rather than a shortcoming: both machines end
    /// up naming the same id, which is what makes a task spanning two of them
    /// one task.
    fn task_root(state: &DaemonState, session_id: &str, parent: Option<&str>) -> String {
        let mut root = session_id.to_string();
        let mut seen = BTreeSet::from([root.clone()]);
        let mut next = parent.map(str::to_string);
        while let Some(id) = next {
            if !seen.insert(id.clone()) {
                // Somebody's records have a loop in them. Whatever the chain
                // means, it has no top, and the walk has to end somewhere.
                break;
            }
            next = session_parent(state, &id);
            root = id;
        }
        root
    }

    /// Who started a session, as this daemon has it recorded. A session it has
    /// never heard of has no parent it can name, which ends a walk.
    ///
    /// Asked of the session's parentage rather than of a snapshot of it: a
    /// snapshot of a live session lays its screen out as text, and this is one
    /// step of a walk up a fleet, so a snapshot each would draw the screen of
    /// every session between here and the top to read one field off each.
    fn session_parent(state: &DaemonState, session_id: &str) -> Option<String> {
        if let Ok(session) = daemon_session(state, session_id) {
            return session.parentage().1;
        }
        persisted_session(state, session_id)
            .ok()
            .and_then(|session| session.parentage().1)
    }

    fn persisted_session(state: &DaemonState, session_id: &str) -> Result<Arc<PersistedSession>> {
        state
            .persisted_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
            .with_context(|| format!("unknown daemon session {session_id}"))
    }

    fn validate_session_id(session_id: &str) -> Result<()> {
        if session_id.is_empty()
            || session_id.len() > 160
            || !session_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            bail!("invalid daemon session id");
        }
        Ok(())
    }

    /// The PATH a launched session runs with: this home's `~/.local/bin` in
    /// front of the daemon's own, because muxloom provisions its runtimes
    /// there and not every shell a session starts from has it.
    ///
    /// A home is required. `./.local/bin` is a folder in whatever directory
    /// the daemon happened to be started in, and putting that on a child's
    /// PATH would let a same-named executable there shadow the one the session
    /// meant to run; with no home there is nothing to prepend.
    fn path_with_home_bin() -> Option<std::ffi::OsString> {
        let home = crate::config::home_dir_option()?;
        let path = std::env::var_os("PATH")?;
        let mut paths = vec![home.join(".local/bin")];
        paths.extend(std::env::split_paths(&path));
        std::env::join_paths(paths).ok()
    }

    fn executable_available(executable: &str) -> bool {
        if executable.contains('/') {
            return is_executable(Path::new(executable));
        }
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .map(|directory| directory.join(executable))
            .any(|path| is_executable(&path))
            || crate::config::home_dir_option()
                .is_some_and(|home| is_executable(&home.join(".local/bin").join(executable)))
    }

    fn native_list_directory(path: &str) -> Result<DirectoryListing> {
        let path = canonical_directory(path)?;
        let mut directories = fs::read_dir(&path)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_dir()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        directories.sort_by_key(|value| value.to_lowercase());
        Ok(DirectoryListing {
            path: path.to_string_lossy().into_owned(),
            directories,
        })
    }

    fn native_list_files(path: &str) -> Result<FileListing> {
        let path = canonical_directory(path)?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let symlink = file_type.is_symlink();
            // Classify a link by what it points at: a link to a directory has to
            // be enterable, and a link to a file has to be previewable. A broken
            // link resolves to nothing and stays Other.
            let resolved = if symlink {
                fs::metadata(entry.path()).ok().map(|metadata| {
                    if metadata.is_dir() {
                        FileEntryKind::Directory
                    } else if metadata.is_file() {
                        FileEntryKind::File
                    } else {
                        FileEntryKind::Other
                    }
                })
            } else if file_type.is_dir() {
                Some(FileEntryKind::Directory)
            } else if file_type.is_file() {
                Some(FileEntryKind::File)
            } else {
                Some(FileEntryKind::Other)
            };
            let kind = resolved.unwrap_or(FileEntryKind::Other);
            let metadata = if symlink {
                fs::metadata(entry.path()).ok()
            } else {
                entry.metadata().ok()
            };
            entries.push(FileEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: entry.path().to_string_lossy().into_owned(),
                kind,
                symlink,
                size: if kind == FileEntryKind::File {
                    metadata.as_ref().map_or(0, |metadata| metadata.len())
                } else {
                    0
                },
                mtime: metadata
                    .as_ref()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |since_epoch| since_epoch.as_secs()),
            });
        }
        entries.sort_by(|left, right| {
            file_kind_order(left.kind)
                .cmp(&file_kind_order(right.kind))
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        });
        Ok(FileListing {
            truncated: false,
            path: path.to_string_lossy().into_owned(),
            entries,
        })
    }

    fn canonical_directory(path: &str) -> Result<PathBuf> {
        let path = if path.trim().is_empty() { "." } else { path };
        let path = fs::canonicalize(path)
            .with_context(|| format!("failed to resolve directory {path}"))?;
        if !path.is_dir() {
            bail!("not a directory: {}", path.display());
        }
        Ok(path)
    }

    fn file_kind_order(kind: FileEntryKind) -> u8 {
        match kind {
            FileEntryKind::Directory => 0,
            FileEntryKind::Symlink => 1,
            FileEntryKind::File => 2,
            FileEntryKind::Other => 3,
        }
    }

    fn native_preview_file(path: &str, limit: usize) -> Result<FilePreview> {
        let metadata = fs::metadata(path).with_context(|| format!("failed to stat {path}"))?;
        if !metadata.is_file() {
            bail!("not a regular file: {path}");
        }
        let limit = limit.max(1);
        let mut bytes = Vec::new();
        File::open(path)?
            .take(limit as u64)
            .read_to_end(&mut bytes)?;
        let lower = path.to_lowercase();
        let kind = if matches_extension(&lower, &["md", "markdown", "mdown", "mkd"]) {
            FilePreviewKind::Markdown
        } else if matches_extension(
            &lower,
            &[
                "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "pnm", "pbm",
                "pgm", "ppm", "qoi",
            ],
        ) || looks_like_image(&bytes)
        {
            FilePreviewKind::Image
        } else if matches_extension(&lower, &["mp3", "wav", "flac", "aac", "m4a", "ogg", "opus"]) {
            FilePreviewKind::Audio
        } else if matches_extension(
            &lower,
            &["mp4", "m4v", "mov", "mkv", "webm", "avi", "mpeg", "mpg"],
        ) {
            FilePreviewKind::Video
        } else if looks_like_text(&bytes) {
            FilePreviewKind::Text
        } else {
            FilePreviewKind::Binary
        };
        let mime = match kind {
            FilePreviewKind::Text => "text/plain",
            FilePreviewKind::Markdown => "text/markdown",
            FilePreviewKind::Image => "image/*",
            FilePreviewKind::Audio => "audio/*",
            FilePreviewKind::Video => "video/*",
            FilePreviewKind::Binary => "application/octet-stream",
        };
        let content = if matches!(kind, FilePreviewKind::Text | FilePreviewKind::Markdown) {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            String::new()
        };
        Ok(FilePreview {
            path: path.into(),
            mime: mime.into(),
            kind,
            size: metadata.len(),
            content,
            truncated: metadata.len() > limit as u64,
            starts_mid_file: false,
        })
    }

    fn matches_extension(path: &str, extensions: &[&str]) -> bool {
        Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extensions.contains(&extension))
    }

    fn looks_like_text(bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        if bytes.iter().take(8192).any(|&byte| byte == 0) {
            return false;
        }
        if std::str::from_utf8(bytes).is_ok() {
            return true;
        }
        let controls = bytes
            .iter()
            .filter(|&&byte| byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t' | 0x0c))
            .count();
        controls.saturating_mul(100) < bytes.len()
    }

    fn looks_like_image(bytes: &[u8]) -> bool {
        bytes.starts_with(b"\x89PNG\r\n\x1a\n")
            || bytes.starts_with(b"\xff\xd8\xff")
            || bytes.starts_with(b"GIF87a")
            || bytes.starts_with(b"GIF89a")
            || bytes.starts_with(b"BM")
            || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
            || bytes.starts_with(b"II*\0")
            || bytes.starts_with(b"MM\0*")
            || bytes.starts_with(b"qoif")
            || matches!(
                bytes.get(..2),
                Some(b"P1") | Some(b"P2") | Some(b"P3") | Some(b"P4") | Some(b"P5") | Some(b"P6")
            )
    }

    fn is_executable(path: &Path) -> bool {
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }

    impl PersistedSession {
        /// This session's id and the one that started it. A chain from a live
        /// session up to the one that started it can pass through an ancestor
        /// that has since been put down, so the archive answers this too.
        fn parentage(&self) -> (String, Option<String>) {
            let metadata = self
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (metadata.id.clone(), metadata.parent.clone())
        }

        fn snapshot(&self) -> DaemonSession {
            self.metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        /// The capture to search and the name to answer with, or nothing at all
        /// when this session keeps no capture.
        fn searchable_capture(&self) -> Option<SearchableCapture> {
            let metadata = self
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (!metadata.temporary).then(|| {
                (
                    metadata.id.clone(),
                    metadata.label.clone(),
                    self.history_path.clone(),
                )
            })
        }

        /// Write this record to its file, unless the file is gone on purpose.
        ///
        /// A handle to a record outlives its removal from the archive index:
        /// every round that walks the sessions takes the handles under the lock
        /// and does its work after letting go, so a rewrite can still be in
        /// flight when a delete lands. Writing it afterwards puts the file back,
        /// the next daemon reads it in at startup, and the session the person
        /// deleted is in their archive again - permanently, because nothing
        /// looks at that file again to notice it should not exist.
        ///
        /// The gate is held across the write, and [`Self::discard`] takes it to
        /// remove the file, so the two cannot cross: either the write finishes
        /// and the delete takes it away, or the delete goes first and the write
        /// is dropped.
        fn persist(&self, metadata: &DaemonSession) -> Result<()> {
            let discarded = self
                .discarded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *discarded {
                return Ok(());
            }
            persist_session_metadata(&self.metadata_path, metadata)
        }

        /// Take this record off disk for good. Anything still holding a handle
        /// and about to write finds the gate shut and writes nothing.
        fn discard(&self) {
            let mut discarded = self
                .discarded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *discarded = true;
            let _ = fs::remove_file(&self.metadata_path);
        }

        fn archive(&self) -> Result<()> {
            let metadata = {
                let mut metadata = self
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if metadata.temporary {
                    bail!("temporary sessions cannot be archived");
                }
                metadata.archived = true;
                metadata.dead = true;
                metadata.pid = None;
                metadata.working = false;
                metadata.needs_attention = false;
                metadata.attention_reason = None;
                metadata.archived_at.get_or_insert_with(now_secs);
                metadata.clone()
            };
            self.persist(&metadata)
        }

        fn line_count(&self) -> Result<usize> {
            if let Some(count) = self.line_count.get() {
                return Ok(*count);
            }
            let count = count_history_lines(&self.history_path, u64::MAX)?;
            let _ = self.line_count.set(count);
            Ok(count)
        }

        fn read_history(
            &self,
            offset_from_bottom: usize,
            lines: usize,
            rendered: bool,
            anchor: Anchor,
        ) -> Result<HistoryRead> {
            if self.snapshot().temporary {
                return Ok(HistoryRead::empty());
            }
            if rendered {
                // A record keeps no screen, so whether the session ended on
                // the alternate screen is unknown here; reading on is what
                // finds its rows if it did not.
                return render_history_file(
                    &self.history_path,
                    self.columns,
                    self.rows,
                    offset_from_bottom,
                    lines,
                    SCROLLBACK_SEED_BYTES_MIN,
                    SCROLLBACK_SEED_BYTES_MAX,
                    anchor,
                    false,
                );
            }
            read_history_file(
                &self.history_path,
                self.line_count()?,
                self.rows,
                offset_from_bottom,
                lines,
            )
        }

        fn search_history(
            &self,
            query: &str,
            max_matches: usize,
        ) -> Result<Vec<DaemonHistoryMatch>> {
            if self.snapshot().temporary {
                return Ok(Vec::new());
            }
            search_history_file(&self.history_path, query, max_matches)
        }
    }

    impl ManagedSession {
        fn session_id(&self) -> String {
            self.metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .id
                .clone()
        }

        fn temporary(&self) -> bool {
            self.metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .temporary
        }

        /// The capture to search and the name to answer with, or nothing at all
        /// when this session keeps no capture.
        ///
        /// Read off the metadata alone: naming a session is not a question the
        /// screen answers, and drawing one per session is what a search of the
        /// whole machine exists to avoid. Handing back the path rather than
        /// doing the search is what lets the caller let go of the session
        /// before reading hundreds of megabytes off the disk.
        fn searchable_capture(&self) -> Option<SearchableCapture> {
            let metadata = self
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (!metadata.temporary).then(|| {
                (
                    metadata.id.clone(),
                    metadata.label.clone(),
                    self.history_path.clone(),
                )
            })
        }

        /// The last answer visible on the session's screen, or the last one
        /// that was.
        ///
        /// `visible_screen` is the screen as the terminal draws it rather than
        /// the bytes that drew it: an agent paints its window with cursor
        /// moves, so the raw stream has no lines in it - a status bar arrives
        /// as `manualmodeon?forshortcuts` and the composer arrives one
        /// keystroke at a time, each repaint appended to the last. Rendering
        /// first is what makes the difference between reading a sentence and
        /// reading the pixels it was written with.
        /// `visible_screen` is `None` for a screen nothing will paint again:
        /// the final reading has already been taken and kept, and drawing the
        /// grid a second time could only reach the same answer.
        fn recap_on_screen(&self, kind: AgentKind, visible_screen: Option<&str>) -> Option<String> {
            let drawn = visible_screen.and_then(|screen| extract_recap(kind, screen));
            let mut kept = self
                .screen_recap
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if drawn.is_some() {
                kept.clone_from(&drawn);
                return drawn;
            }
            kept.clone()
        }

        /// This session's id and the one that started it, read off the
        /// metadata alone.
        ///
        /// The cheap half of [`Self::snapshot`], for the callers that only ever
        /// wanted the parent link: nothing here touches the screen lock, so
        /// asking the whole machine costs a map walk rather than a room full of
        /// grids laid out as text.
        fn parentage(&self) -> (String, Option<String>) {
            let metadata = self
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (metadata.id.clone(), metadata.parent.clone())
        }

        /// Whether this session has stopped, however it stopped: retired, or
        /// simply over.
        ///
        /// Read from the two flags that say so rather than from a snapshot,
        /// because taking a snapshot of a session that has not stopped lays
        /// its screen out as text -- and a caller asking this question is
        /// usually about to throw the running ones away.
        fn stopped(&self) -> bool {
            self.archived.load(Ordering::Relaxed)
                || self
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .dead
        }

        fn snapshot(&self) -> DaemonSession {
            let mut snapshot = self
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            snapshot.archived = self.archived.load(Ordering::Relaxed);
            // The opening words this daemon heard outrank the ones it loaded;
            // an adopted session holds only what the last generation wrote,
            // and that must survive the re-persist adoption does.
            if let Some(prompt) = self
                .first_prompt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
            {
                snapshot.first_prompt = Some(prompt);
            }
            if let Ok(kind) = snapshot.kind.parse::<AgentKind>() {
                // Drawn once and read five ways. Laying the grid out as text is
                // most of what classifying a session costs, and every reading
                // below wants the same picture of the same moment - so taking
                // it twice would not only cost twice, it would let the screen
                // move in between and answer two questions about two screens.
                //
                // A stopped session is where that stops being true. Nothing
                // paints one, so its picture is finished: the recap is the only
                // reading still wanted from it, and once that has been taken it
                // has been taken for good. The record stays in the map for as
                // long as the daemon runs, so without this the share of every
                // listing spent redrawing screens that cannot move grows with
                // uptime -- a third of them here, after a night.
                let stopped = snapshot.dead || snapshot.archived;
                let visible_screen =
                    match stopped && self.screen_settled.swap(true, Ordering::Relaxed) {
                        true => None,
                        false => Some(self.visible_screen()),
                    };
                // What the runtime wrote down about itself beats anything read
                // off its screen: it is the turn as the agent meant it, not
                // the frame the terminal happened to be painting.
                let native = {
                    let native = self
                        .native
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    native
                        .claim
                        .as_ref()
                        .map(|claim| (claim.id.clone(), claim.title.clone(), claim.recap.clone()))
                };
                let mut native_recap = None;
                if let Some((id, title, recap)) = native {
                    snapshot.thread = Some(id);
                    if title.is_some() {
                        snapshot.title = title;
                    }
                    native_recap = recap;
                }
                // Only when the runtime's own account of itself is not to be
                // had. What it wrote down is the turn as the agent meant it;
                // the screen is a guess at the same thing.
                snapshot.recap =
                    native_recap.or_else(|| self.recap_on_screen(kind, visible_screen.as_deref()));
                if stopped {
                    snapshot.pid = None;
                    snapshot.working = false;
                    snapshot.needs_attention = false;
                    snapshot.attention_reason = None;
                    snapshot.composer = None;
                } else {
                    // A running session is never the settled one, so the screen
                    // was drawn above and every reading below has it.
                    let visible_screen = visible_screen.unwrap_or_else(|| Arc::from(""));
                    snapshot.composer = composer(kind, &visible_screen);
                    // What the session is doing is read off its terminal —
                    // the title it writes, how often it paints, whether it
                    // hid the cursor — and never off the words on its screen
                    // (see `crate::activity`). The words are read afterwards,
                    // and only to say what a waiting session is waiting on.
                    // A frame replayed into an adopted session was fed with no
                    // time on it, so it can show a dialog but never a turn.
                    let activity = self
                        .activity
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .report(now_ms());
                    let (status, reason) = if kind == AgentKind::Terminal {
                        // A plain terminal is doing something when its shell
                        // has a child to wait on, and asking something only
                        // when that child has gone quiet with the cursor
                        // parked after its question.
                        let busy = snapshot.pid.is_some_and(has_child_process);
                        terminal_status(&activity, busy, &self.cursor_row())
                    } else {
                        let last_input = self.last_input.load(Ordering::Relaxed);
                        classify_agent_status(kind, &activity, &visible_screen, Some(last_input))
                    };
                    snapshot.working = status == Status::Working;
                    snapshot.needs_attention = status == Status::Waiting;
                    snapshot.attention_reason = reason;
                    if snapshot.working && !self.manual_stop_latched.load(Ordering::Acquire) {
                        self.turn_active_since_submit.store(true, Ordering::Release);
                    }
                    // A trigger that fired asked for someone: it outranks the
                    // classification, which only knows what is on screen.
                    if let Some(notice) = self
                        .notice
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone()
                    {
                        snapshot.attention_reason = Some(notice);
                        snapshot.needs_attention = true;
                        snapshot.working = false;
                    }
                }
            }
            snapshot
        }

        /// Mark a tell owed to this session's parent - but only for what
        /// counts as an edge: a child with a parent, alive, and now asking
        /// for attention. The first tell fires as the classification turns;
        /// while the *same* question sits there the tells run out along
        /// `PARENT_ALERT_REMINDERS_MS` and then stop, because a stuck screen,
        /// most of all a wrongly-classified one, must not become a
        /// minute-ticker at its parent.
        ///
        /// What makes the next question a *different* one is the child having
        /// stopped waiting for `PARENT_ALERT_SETTLE_MS` first. The keys still
        /// say which question it is, and a new one after a settled stretch is
        /// told about at once, schedule and all - but a key that changes while
        /// the child has been waiting the whole time is a reading changing, not
        /// the child moving, and it buys nothing.
        ///
        /// This is the difference between a leash and a leash with a catch on
        /// it. Both keys are read off a live session: the reason off the
        /// screen, the last words out of the runtime's transcript when it has
        /// one and off the screen when it does not. A claim dropped and
        /// retaken swaps the second reading for the other source's answer -
        /// a *different* string, not a missing one - while the child sits on
        /// the very same dialog it has sat on all afternoon. Every such swap
        /// used to start the count at zero with the first tell due at once,
        /// which is how one parked child spent twelve hours telling its parent
        /// about itself fifty times in the words of the schedule that exists
        /// to stop exactly that.
        ///
        /// An attention pass that reads *not* attention is therefore the only
        /// thing that refills the tank, and only by lasting: a classifier
        /// blinking off for a pass and back is nowhere near the settle time,
        /// and a child that answers one dialog and lands on the next inside a
        /// minute rides the schedule it was already on - which owes it a
        /// reminder at the minute mark anyway.
        ///
        /// Marking is cheap and unconditional because a daemon does not know
        /// whether any controller will ever ask for these; the gate that turns
        /// the feature off is the controller's own config, on the way out.
        fn note_parent_alert(&self, snapshot: &DaemonSession) {
            if snapshot.parent.is_none() || snapshot.dead || snapshot.archived {
                return;
            }
            let now = now_ms();
            if !snapshot.needs_attention {
                // Not waiting is not nothing to record: it is the only reading
                // that can make the next question a new one. Timed from the
                // first pass that saw it, so that how long the child has been
                // free is a fact about the child rather than about how often
                // anybody happened to look.
                if let Some(edge) = self
                    .alert_edge
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_mut()
                    && edge.free_since == 0
                {
                    edge.free_since = now;
                }
                return;
            }
            let reason_key = snapshot.attention_reason.clone().unwrap_or_default();
            let recap_key = snapshot
                .recap
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            // The child is waiting, so whatever free stretch it was in has
            // ended - closed here, before anything below can return early on
            // this pass. A stretch left standing while a tell is pending would
            // be spent minutes later by a child that has been waiting all
            // along, which is the catch this is here to take off the leash.
            let settled = {
                let mut guard = self
                    .alert_edge
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match guard.as_mut() {
                    Some(edge) => {
                        let settled = edge.free_since != 0
                            && now.saturating_sub(edge.free_since) >= PARENT_ALERT_SETTLE_MS;
                        edge.free_since = 0;
                        settled
                    }
                    None => false,
                }
            };
            if self.alert_pending.load(Ordering::Relaxed) {
                return;
            }
            let mut guard = self
                .alert_edge
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let replace = match guard.as_ref() {
                // Both keys are readings, and a reading can be missing or come
                // from the other source while the question behind it does not
                // move: the runtime drops and retakes its transcript claim and
                // the last words fall back to the screen's answer, a screen
                // behind a modal has no last word to scrape at all. An edge
                // replaced on any of that is the ceiling coming off - the count
                // starts at zero, the first tell is due at once, and the parent
                // gets the minute-ticker this schedule exists to prevent. So a
                // key change is only news about a child that has been seen free
                // long enough for there to be a new question to be news about.
                Some(edge) => {
                    settled
                        && (edge.reason_key != reason_key
                            || (!recap_key.is_empty()
                                && !edge.recap_key.is_empty()
                                && edge.recap_key != recap_key))
                }
                None => true,
            };
            if replace {
                // A new question: told about like it is new, schedule and all.
                *guard = Some(AlertEdge {
                    reason_key,
                    recap_key,
                    told: 0,
                    last_claimed_at: 0,
                    free_since: 0,
                });
            } else if let Some(edge) = guard.as_mut()
                && edge.recap_key.is_empty()
            {
                // The reading that was missing when this edge was installed,
                // arriving late. Learning it costs nothing, changes nothing
                // owed, and is what lets the next *real* change be seen as one
                // rather than measured against a blank.
                edge.recap_key = recap_key;
            }
            let edge = guard.as_mut().expect("an edge was just installed");
            // `told` counts what has been claimed for this pair, first tell
            // included; reminder n (1-based) waits PARENT_ALERT_REMINDERS[n-1]
            // since the last claim, and nothing is ever due past the schedule.
            let due = match edge.told {
                0 => true,
                n if usize::try_from(n).is_ok_and(|n| n <= PARENT_ALERT_REMINDERS_MS.len()) => {
                    now.saturating_sub(edge.last_claimed_at)
                        >= PARENT_ALERT_REMINDERS_MS[usize::try_from(n).unwrap() - 1]
                }
                _ => false,
            };
            if !due {
                return;
            }
            edge.told += 1;
            edge.last_claimed_at = now;
            drop(guard);
            self.alert_pending.store(true, Ordering::Relaxed);
        }

        /// Hand the marked tell over, once. The controller that takes it owns
        /// the delivery; if the delivery fails, the schedule above covers it:
        /// the still-unanswered question is a reminder away, not an hour.
        /// A child that died or was archived while waiting says nothing: its
        /// prompt is not asking anybody any more.
        fn take_parent_alert(&self) -> Option<ParentAlert> {
            if !self.alert_pending.swap(false, Ordering::AcqRel) {
                return None;
            }
            let snapshot = self.snapshot();
            if snapshot.dead || snapshot.archived {
                return None;
            }
            let parent_session_id = snapshot.parent.clone()?;
            let at = self
                .alert_edge
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .map(|edge| edge.last_claimed_at)
                .unwrap_or(0);
            Some(ParentAlert {
                session_id: snapshot.id.clone(),
                parent_session_id,
                parent_machine: snapshot.parent_machine.clone(),
                kind: snapshot.kind.clone(),
                label: snapshot.label.clone(),
                attention_reason: snapshot.attention_reason.clone(),
                recap: snapshot.recap.clone(),
                at,
            })
        }

        /// Write what this session is to its file, unless the file is gone on
        /// purpose.
        ///
        /// A handle to a session outlives its removal from the map: the rounds
        /// that walk the sessions take the handles under the lock and do the
        /// work - drawing a screen, syncing a file - after letting go, so a
        /// write can still be in flight when a delete lands. Writing it
        /// afterwards puts the record back, the next daemon reads it in at
        /// startup, and the session the person deleted is in their archive
        /// again for good. The pump loop has always checked the map before
        /// recording a death for exactly this reason; this is that check, made
        /// the session's own and unmissable.
        ///
        /// The gate is held across the write and [`Self::discard`] takes it to
        /// remove the file, so the two cannot cross.
        fn persist_metadata(&self) -> Result<()> {
            // Snapshot and write as one step. Each was taken on its own, so a
            // round that snapshotted a moment before a rename could write after
            // it, and the name on disk went back to the old one — invisible
            // until the next daemon generation read the record in, and then the
            // rename had simply never happened. Every caller arrives holding
            // none of this session's other locks, so this one is outermost.
            let _ordered = self
                .persisting
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Outside the gate: a snapshot draws this session's screen and
            // takes its own locks, and the gate is only ever the innermost one.
            let record = self.snapshot();
            let discarded = self
                .discarded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *discarded {
                return Ok(());
            }
            persist_session_metadata(&self.metadata_path, &record)
        }

        /// Take this session's record off disk for good. Anything still holding
        /// a handle and about to write finds the gate shut and writes nothing.
        fn discard(&self) {
            let mut discarded = self
                .discarded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *discarded = true;
            let _ = fs::remove_file(&self.metadata_path);
        }

        fn keeper_frame(&self, kind: u8, payload: &[u8]) -> Result<()> {
            let mut stream = self
                .keeper
                .lock()
                .map_err(|_| anyhow!("session keeper stream is poisoned"))?;
            keeper::write_frame(&mut *stream, kind, payload)
                .context("failed to reach the session keeper")
        }

        fn resize(&self, columns: u16, rows: u16) -> Result<()> {
            let columns = columns.max(20);
            let rows = rows.max(5);
            // Serialize concurrent resizes under `resize_lock` while releasing
            // `self.screen` before sending the keeper frame, avoiding both
            // size-divergence races and cross-process stalls on `self.screen`.
            let _resize_guard = self
                .resize_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.columns.load(Ordering::Relaxed) == columns
                && self.rows.load(Ordering::Relaxed) == rows
            {
                return Ok(());
            }
            self.resize_gen.fetch_add(1, Ordering::AcqRel);
            self.columns.store(columns, Ordering::Relaxed);
            self.rows.store(rows, Ordering::Relaxed);
            self.activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .note_redraw(now_ms());
            {
                let mut screen = self
                    .screen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.screen_seq.fetch_add(1, Ordering::AcqRel);
                let scrolled = resize_parser(&mut screen, rows, columns);
                let mut inline = self
                    .inline
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inline.on_resize(screen.screen().alternate_screen(), rows, columns, scrolled);
                inline.reset();
            }
            if let Some(live_parser) = self
                .live_screen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_mut()
            {
                let _ = resize_parser(live_parser, rows, columns);
            }
            // Announce the new PTY dimensions in-band to every attached viewer
            // before delivering `SIGWINCH` to the keeper child so post-resize
            // redraw frames are parsed at `(columns, rows)` everywhere.
            self.broadcast(0, &muxloom_size_osc(columns, rows));
            let mut payload = [0u8; 4];
            payload[..2].copy_from_slice(&columns.to_be_bytes());
            payload[2..].copy_from_slice(&rows.to_be_bytes());
            self.keeper_frame(keeper::frame::RESIZE, &payload)
        }

        fn resize_for_client(&self, client_id: u64, columns: u16, rows: u16) -> Result<()> {
            let cols = columns.max(20);
            let rows = rows.max(5);
            let now = now_ms();
            let (yield_to_other, matching_streams) = {
                let mut subscribers = self
                    .subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut my_latest = 0u64;
                let mut other_latest = 0u64;
                let mut streams = Vec::new();
                for sub in subscribers.values_mut() {
                    if sub.client_id == client_id {
                        sub.columns = cols;
                        sub.rows = rows;
                        my_latest = my_latest.max(sub.last_active_ms);
                        streams.push((sub.stream_id, Arc::clone(&sub.writer)));
                    } else {
                        other_latest = other_latest.max(sub.last_active_ms);
                    }
                }
                let yield_to_other = other_latest > my_latest
                    && now.saturating_sub(other_latest) < ACTIVE_VIEWER_LEASE_MS;
                if !yield_to_other {
                    for sub in subscribers.values_mut() {
                        if sub.client_id == client_id {
                            sub.last_active_ms = now;
                        }
                    }
                }
                (yield_to_other, streams)
            };
            if yield_to_other {
                let cur_cols = self.columns.load(Ordering::Relaxed);
                let cur_rows = self.rows.load(Ordering::Relaxed);
                let osc = muxloom_size_osc(cur_cols, cur_rows);
                for (stream_id, writer) in matching_streams {
                    let _ = write_frame(&writer, &Frame::data(stream_id, 0, &osc, true));
                }
                return Ok(());
            }
            self.resize(cols, rows)
        }

        fn write_subscriber_input(&self, subscriber_id: u64, bytes: &[u8]) -> Result<()> {
            let is_focus_event = bytes == b"\x1b[I" || bytes == b"\x1b[O";
            if is_focus_event {
                let multi = self
                    .subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len()
                    > 1;
                // Do not let a secondary viewer losing window focus tell the
                // child TUI that focus was lost while another viewer is still
                // watching it, and never treat passive focus events as typing.
                if multi && bytes == b"\x1b[O" {
                    return Ok(());
                }
                return self.write_input(bytes);
            }
            let target_size = {
                let now = now_ms();
                let mut subscribers = self
                    .subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                subscribers.get_mut(&subscriber_id).map(|sub| {
                    sub.last_active_ms = now;
                    (sub.columns, sub.rows)
                })
            };
            if let Some((cols, rows)) = target_size
                && (self.columns.load(Ordering::Relaxed) != cols
                    || self.rows.load(Ordering::Relaxed) != rows)
            {
                let _ = self.resize(cols, rows);
            }
            self.write_input(bytes)
        }

        fn remove_subscriber(&self, subscriber_id: u64) {
            let restore_size = {
                let mut subscribers = self
                    .subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                subscribers.remove(&subscriber_id);
                subscribers
                    .iter()
                    .max_by_key(|(id, sub)| (sub.last_active_ms, **id))
                    .map(|(_, sub)| (sub.columns, sub.rows))
            };
            if let Some((cols, rows)) = restore_size
                && !self.stopped()
                && (self.columns.load(Ordering::Relaxed) != cols
                    || self.rows.load(Ordering::Relaxed) != rows)
            {
                let _ = self.resize(cols, rows);
            }
        }

        /// Note that something was just submitted to this session, which is
        /// what the agent list orders by. Written through to the record now
        /// and then rather than on every line: often enough that a daemon
        /// generation reading the record in keeps the order, and seldom enough
        /// that a session being typed into is not rewriting its file per line.
        fn mark_used(&self, now: u64) {
            const WRITE_THROUGH_SECS: u64 = 60;
            let stale = {
                let mut metadata = self
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let stale = metadata
                    .used_at
                    .is_none_or(|used| now.saturating_sub(used) >= WRITE_THROUGH_SECS);
                metadata.used_at = Some(now);
                stale
            };
            if stale {
                let _ = self.persist_metadata();
            }
        }

        fn write_input(&self, bytes: &[u8]) -> Result<()> {
            // Someone is typing here, so whatever a trigger wanted looked at
            // has been looked at.
            self.notice
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            // Take the clock by swapping, not storing: whether anything was
            // ever asked of this session before this payload is what tells
            // the opening words from the sentence that followed them. Only
            // the very first input can be the opening of the conversation,
            // and a prompt the daemon missed - typed at a terminal in pieces
            // too small to record - is not to be invented from a later one.
            let now = now_ms();
            let ever_asked = self.last_input.swap(now, Ordering::Relaxed) != 0;
            // What the session writes back in the next moment is the echo of
            // this, not a turn.
            self.activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .note_input(now);
            let manual_interrupt = input_is_manual_interrupt(bytes);
            let submitted = bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n'));
            if manual_interrupt {
                self.manual_stop_latched.store(true, Ordering::Release);
                self.turn_active_since_submit
                    .store(false, Ordering::Release);
            } else if submitted {
                self.manual_stop_latched.store(false, Ordering::Release);
                self.turn_active_since_submit.store(true, Ordering::Release);
                self.drain_handled_seq.store(0, Ordering::Release);
            }
            if submitted {
                self.last_submission.store(now, Ordering::Relaxed);
                self.mark_used(now / 1000);
            }
            if !ever_asked && self.first_prompt_armed.load(Ordering::Relaxed) {
                self.record_first_prompt(bytes);
            }
            self.keeper_frame(keeper::frame::DATA, bytes)
        }

        /// Keep the first words this session was opened with, in the daemon's
        /// own hearing.
        ///
        /// A submission arrives whole - delivered messages as one bracketed
        /// paste, controller input as one payload - while keystrokes typed at
        /// an attached terminal arrive a few bytes at a time, each too short
        /// to pass the length floor and the escape-sequence guard. So the
        /// first payload that reads as a sentence is the opening line, and
        /// nothing later overwrites it.
        fn record_first_prompt(&self, bytes: &[u8]) {
            if self
                .first_prompt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some()
            {
                return;
            }
            let Ok(submitted) = std::str::from_utf8(bytes) else {
                return;
            };
            // The paste brackets and the Enter that submits are how the text
            // travelled, not what was said; an escape anywhere else is raw
            // key noise, not words.
            let submitted = submitted.replace("\x1b[200~", "").replace("\x1b[201~", "");
            let submitted = submitted.trim();
            if submitted.contains('\x1b')
                || submitted.chars().count() < crate::native_history::MIN_FIRST_TEXT_CHARS
            {
                return;
            }
            {
                let mut first = self
                    .first_prompt
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if first.is_some() {
                    return;
                }
                *first = Some(submitted.to_string());
            }
            // The one write that makes the opening outlive this daemon: a
            // restarted generation that never heard what the session was
            // asked cannot check its claim against content.
            let _ = self.persist_metadata();
        }

        fn set_notice(&self, text: String) {
            *self
                .notice
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(text);
            let _ = self.persist_metadata();
        }

        fn archive(&self) -> Result<()> {
            if self.temporary() {
                bail!("temporary sessions cannot be archived");
            }
            self.archived.store(true, Ordering::Relaxed);
            self.stop()?;
            self.mark_dead();
            Ok(())
        }

        /// Ask the keeper to kill the child. The death lands asynchronously on
        /// the session's reader thread; an unreachable keeper falls back to
        /// signalling the child directly so a stop always means stop.
        fn stop(&self) -> Result<()> {
            if self.keeper_frame(keeper::frame::KILL, &[]).is_err()
                && let Some(pid) = self
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pid
            {
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
            }
            Ok(())
        }

        /// Dismiss a keeper whose child is gone; it removes its socket and
        /// exits. Harmless if the keeper already left.
        fn send_quit(&self) {
            let _ = self.keeper_frame(keeper::frame::QUIT, &[]);
        }

        /// The mode preamble every attaching client needs before row content:
        /// the screen buffer the daemon is on and a full clear.
        fn screen_preamble(screen: &vt100::Screen) -> Vec<u8> {
            // Match the client's active screen buffer.  A fresh client parser
            // starts in the primary buffer, so explicitly enter/leave alt to
            // match the daemon's state.
            let mut out = if screen.alternate_screen() {
                b"\x1b[?1049h".to_vec()
            } else {
                b"\x1b[?1049l".to_vec()
            };
            out.extend_from_slice(b"\x1b[2J");
            out
        }

        fn format_screen_snapshot(
            screen: &vt100::Parser,
            inline: &InlineScrollback,
            title: Option<&str>,
        ) -> Vec<u8> {
            let view = screen.screen();
            let (rows, cols) = view.size();
            let size_osc = muxloom_size_osc(cols.max(20), rows.max(5));
            let mut out = Vec::new();
            if view.alternate_screen()
                && let Some(primary) = inline.primary_snapshot()
            {
                // Restore non-empty primary screen contents first so exiting
                // alt-screen after attaching on alt returns to the real
                // primary screen rather than a blank buffer.
                out.extend_from_slice(b"\x1b[?1049l\x1b[2J");
                out.extend_from_slice(&size_osc);
                out.extend_from_slice(primary);
            }
            out.extend_from_slice(&Self::screen_preamble(view));
            out.extend_from_slice(&size_osc);
            if let Some(title) = title {
                let clean: String = title.chars().filter(|c| !c.is_control()).collect();
                if !clean.is_empty() {
                    out.extend_from_slice(format!("\x1b]0;{clean}\x07").as_bytes());
                }
            }
            out.extend_from_slice(&format_screen_state(view, inline));
            if let Some(region) = inline.region_sequence() {
                out.extend_from_slice(b"\x1b7");
                out.extend_from_slice(region.as_bytes());
                out.extend_from_slice(b"\x1b8");
            }
            if inline.focus_events() {
                out.extend_from_slice(b"\x1b[?1004h");
            }
            match inline.alternate_scroll_setting() {
                Some(true) => out.extend_from_slice(b"\x1b[?1007h"),
                Some(false) => out.extend_from_slice(b"\x1b[?1007l"),
                None => {}
            }
            if !inline.auto_wrap() {
                out.extend_from_slice(b"\x1b[?7l");
            }
            out
        }

        #[cfg(test)]
        fn screen_snapshot(&self) -> Vec<u8> {
            let screen = self
                .screen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let inline = self
                .inline
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let title = self
                .activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .title()
                .map(str::to_string);
            Self::format_screen_snapshot(&screen, &inline, title.as_deref())
        }

        /// Take in everything the session has just written: the screen the
        /// daemon keeps of it, what that says about whether it is working, and
        /// how far its transcript has got.
        ///
        /// Every byte every session produces arrives here, on the thread
        /// draining that session's PTY, in whatever sized pieces the PTY hands
        /// over - an agent repainting its window does so a few hundred bytes at
        /// a time, tens of times a second. So this runs on the critical path of
        /// the child's own output, and work proportional to anything but
        /// The screen laid out as text. Walking the grid is most of what
        /// classifying a session costs, and only output and a resize can change
        /// what the walk would find -- so a reading taken since the last of
        /// those is that reading again. Without this a machine full of sessions
        /// sitting still laid the same unchanged pictures out over and over:
        /// once per listing round, once per trigger pass, once per draft check,
        /// each of them taking the screen lock away from the reader thread that
        /// wants it to paint.
        fn visible_screen(&self) -> Arc<str> {
            let wanted = self.screen_seq.load(Ordering::Acquire);
            if let Some((taken_at, text)) = self
                .screen_text
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                && *taken_at == wanted
            {
                return Arc::clone(text);
            }
            let (taken_at, drawn) = {
                let screen = self
                    .screen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // Read while holding the lock the mutators bump it under, so
                // the count and the picture are the same moment.
                (
                    self.screen_seq.load(Ordering::Acquire),
                    Arc::<str>::from(screen.screen().contents()),
                )
            };
            let mut kept = self
                .screen_text
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Two readings can race past each other on the way here; the older
            // one must not be the one that stays.
            if kept.as_ref().is_none_or(|(seen, _)| *seen < taken_at) {
                *kept = Some((taken_at, Arc::clone(&drawn)));
            }
            drawn
        }

        /// How long the log is, in lines: what was in it before this daemon
        /// began counting, plus everything counted since.
        fn total_lines(&self) -> usize {
            let inherited = *self.inherited_lines.get_or_init(|| {
                if self.inherited_bytes == 0 {
                    return 0;
                }
                // A log that cannot be read is not a log with nothing in it,
                // but the read below is the same read that is about to fail
                // and say so properly. Reporting the part this daemon did
                // count is the honest floor.
                count_history_lines(&self.history_path, self.inherited_bytes).unwrap_or(0)
            });
            inherited.saturating_add(self.line_count.load(Ordering::Relaxed))
        }

        /// `bytes` does not belong in it.
        fn record_output(&self, bytes: &[u8]) -> u64 {
            self.record_output_at(bytes, now_ms())
        }

        /// [`Self::record_output`] for bytes heard at `at` — or replayed out
        /// of a record rather than heard, with `at == 0`: a replayed frame
        /// says what the session drew, not what it is doing.
        fn record_output_at(&self, bytes: &[u8], at: u64) -> u64 {
            self.line_count.fetch_add(
                bytes.iter().filter(|&&byte| byte == b'\n').count(),
                Ordering::Relaxed,
            );
            let seq = {
                let mut screen = self
                    .screen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut inline = self
                    .inline
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // Before the grid moves, so a reading that has not yet taken
                // this lock cannot mistake the picture it is about to get for
                // the one it already has.
                let next_seq = self.screen_seq.fetch_add(1, Ordering::AcqRel) + 1;
                // Route through the same InlineScrollback the client uses so the
                // daemon's screen state stays consistent with what a client
                // would render (scroll-region rewriting included).
                inline.process(&mut screen, bytes);
                next_seq
            };
            self.activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .process(bytes, at);
            if at != 0 {
                self.live_output_heard.store(true, Ordering::Release);
                if !self.live_composer_ready.load(Ordering::Relaxed) {
                    let mut live_guard = self
                        .live_screen
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(parser) = live_guard.as_mut() {
                        parser.process(bytes);
                        let kind = self
                            .metadata
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .kind
                            .parse::<AgentKind>()
                            .ok();
                        let ready = match kind {
                            Some(AgentKind::Terminal) | None => true,
                            Some(kind) => {
                                composer(kind, &parser.screen().contents()) == Some(Composer::Ready)
                            }
                        };
                        if ready {
                            self.live_composer_ready.store(true, Ordering::Release);
                            *live_guard = None;
                        }
                    } else {
                        self.live_composer_ready.store(true, Ordering::Release);
                    }
                }
            }
            seq
        }

        /// Where a plain terminal's cursor sits, for reading whether the
        /// program in it is waiting on a key.
        fn cursor_row(&self) -> CursorRow {
            let screen = self
                .screen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let screen = screen.screen();
            let (row, column) = screen.cursor_position();
            CursorRow {
                alternate_screen: screen.alternate_screen(),
                before_cursor: screen.contents_between(row, 0, row, column),
            }
        }

        fn broadcast(&self, seq: u64, bytes: &[u8]) {
            let subscribers = self
                .subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let mut failed = Vec::new();
            for (subscriber_id, subscriber) in subscribers {
                if seq != 0 && seq <= subscriber.after_seq {
                    continue;
                }
                if write_frame(
                    &subscriber.writer,
                    &Frame::data(subscriber.stream_id, 0, bytes, true),
                )
                .is_err()
                {
                    // A frame that went out in part leaves everything else on
                    // that connection reading the rest of this payload as its
                    // next header: the client's other streams and its request
                    // responses all sit on this one socket. What failed is the
                    // connection, not the subscription, so close it and let the
                    // client come back rather than hand it garbage.
                    let _ = subscriber
                        .writer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .shutdown(Shutdown::Both);
                    failed.push(subscriber_id);
                }
            }
            if !failed.is_empty() {
                let mut subscribers = self
                    .subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for subscriber_id in failed {
                    subscribers.remove(&subscriber_id);
                }
            }
        }

        fn mark_dead(&self) {
            {
                let mut metadata = self
                    .metadata
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                metadata.dead = true;
                metadata.pid = None;
                // The first death is the one that counts: a record read again
                // by a later generation must not be restamped with the moment
                // that generation noticed it was gone.
                metadata.archived_at.get_or_insert_with(now_secs);
            }
            let subscribers = std::mem::take(
                &mut *self
                    .subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            for (_, subscriber) in subscribers {
                let _ = write_frame(
                    &subscriber.writer,
                    &Frame::new(FrameKind::CloseStream, subscriber.stream_id, 0, Vec::new()),
                );
            }
            let _ = self.persist_metadata();
        }

        fn read_history(
            &self,
            offset_from_bottom: usize,
            lines: usize,
            rendered: bool,
            anchor: Anchor,
        ) -> Result<HistoryRead> {
            if self.temporary() {
                return Ok(HistoryRead::empty());
            }
            let rows = self.rows.load(Ordering::Relaxed);
            if rendered {
                if anchor == Anchor::Drawn
                    && offset_from_bottom == 0
                    && let Some(live) = self.live_screen_page(lines)
                {
                    return Ok(live);
                }
                // A window opening inside a full-screen program's repaint
                // never sees the switch that took it there, so whether the
                // session is on the alternate screen is asked of the session.
                let full_screen = self
                    .screen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .screen()
                    .alternate_screen();
                return render_history_file(
                    &self.history_path,
                    self.columns.load(Ordering::Relaxed),
                    rows,
                    offset_from_bottom,
                    lines,
                    SCROLLBACK_SEED_BYTES_MIN,
                    SCROLLBACK_SEED_BYTES_MAX,
                    anchor,
                    full_screen,
                );
            }
            read_history_file(
                &self.history_path,
                self.total_lines(),
                rows,
                offset_from_bottom,
                lines,
            )
        }

        /// The newest `lines` drawn rows, off the emulator the daemon feeds
        /// as the session writes, when that emulator holds all of them.
        ///
        /// The screen a live session is showing is already drawn here, kept
        /// current byte by byte; replaying the log into a fresh emulator to
        /// reach the same picture costs a window of the log per read and
        /// gets it wrong whenever the window opens after a program's last
        /// full paint. A full-screen program is the case where that matters
        /// most: nothing it draws ever scrolls off, so its screen is the whole
        /// of what there is to read, and the replay of a log it has been
        /// repainting in place for hours is a screenful of blanks with the
        /// last few moves drawn over it.
        ///
        /// `None` when the page asks for more rows than are drawn on a screen
        /// that can scroll, which is what the log is for.
        fn live_screen_page(&self, lines: usize) -> Option<HistoryRead> {
            let columns = self.columns.load(Ordering::Relaxed).max(20);
            let (mut rows, alternate_screen) = {
                let screen = self
                    .screen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let screen = screen.screen();
                let rows: Vec<(Vec<u8>, bool)> = screen
                    .rows_formatted(0, columns)
                    .enumerate()
                    .map(|(row, bytes)| {
                        (
                            bytes,
                            u16::try_from(row).is_ok_and(|row| screen.row_wrapped(row)),
                        )
                    })
                    .collect();
                (rows, screen.alternate_screen())
            };
            while rows.last().is_some_and(|(row, _)| row.is_empty()) {
                rows.pop();
            }
            if !alternate_screen && rows.len() < lines.max(1) {
                return None;
            }
            let start = rows.len().saturating_sub(lines.max(1));
            let mut page = Vec::new();
            for (index, (row, wrapped)) in rows.iter().enumerate().skip(start) {
                if index > start {
                    page.push(b'\n');
                }
                page.extend_from_slice(row);
                page.extend_from_slice(b"\x1b[m");
                if *wrapped {
                    page.extend_from_slice(crate::terminal_session::WRAPPED_ROW_MARK);
                }
            }
            Some(HistoryRead {
                rows: page,
                total_lines: rows.len(),
                offset_from_bottom: 0,
                // Off the live grid, so the session's own width is the width.
                columns,
                // A full-screen program's grid is all there is; a screen that
                // scrolls has a log under it this page did not look at.
                reached_start: alternate_screen,
                alternate_screen,
            })
        }

        fn search_history(
            &self,
            query: &str,
            max_matches: usize,
        ) -> Result<Vec<DaemonHistoryMatch>> {
            if self.temporary() {
                return Ok(Vec::new());
            }
            search_history_file(&self.history_path, query, max_matches)
        }
    }

    fn persist_session_metadata(path: &Path, metadata: &DaemonSession) -> Result<()> {
        let nonce = METADATA_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), nonce));
        let result = (|| -> Result<()> {
            let mut file = File::create(&temporary)?;
            file.write_all(&serde_json::to_vec_pretty(metadata)?)?;
            // Reach the disk before the rename publishes the name. A crash in
            // between is exactly the case this metadata exists to survive, and
            // an unsynced rename can leave the record empty rather than stale.
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    /// Newlines in the first `upto` bytes of the log, or in all of it when
    /// that is [`u64::MAX`].
    ///
    /// The bound is what a live session wants. It counts its own output as it
    /// records it, so the only part it cannot account for is the log that was
    /// already there when it started counting - and reading a byte past that
    /// mark would count it twice.
    fn count_history_lines(path: &Path, upto: u64) -> Result<usize> {
        let mut file = File::open(path)
            .with_context(|| format!("failed to open history {}", path.display()))?;
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut lines = 0usize;
        let mut left = upto;
        while left > 0 {
            let want = usize::try_from(left)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            let read = file.read(&mut buffer[..want])?;
            if read == 0 {
                break;
            }
            left -= read as u64;
            lines =
                lines.saturating_add(buffer[..read].iter().filter(|&&byte| byte == b'\n').count());
        }
        Ok(lines)
    }

    /// A page of a session's history as one read returns it.
    struct HistoryRead {
        rows: Vec<u8>,
        /// How many rows the read found in all, its screen included.
        total_lines: usize,
        /// The offset the read could honour, which falls short of the one asked
        /// for when the history does not reach that far.
        offset_from_bottom: usize,
        /// Whether the read started at the beginning of the log.
        ///
        /// This is what separates a page that has found the oldest row there is
        /// from one that only reached as far back as it was asked to. A render
        /// replays a window of the log, so on its own `total_lines` measures
        /// that window; only a read that began at byte zero measures the
        /// session, and a client needs the difference to know where to stop
        /// scrolling.
        reached_start: bool,
        /// Whether the session is on the alternate screen: a full-screen
        /// program holding the whole terminal, whose drawing never scrolls
        /// into history. Only a rendered read can tell.
        alternate_screen: bool,
        /// The width the page was actually drawn at, which is not always the
        /// session's: a window is replayed wide enough that nothing in it is
        /// clamped, so a reader is told what it is looking at rather than
        /// laying the rows out against a width they were not drawn for. Zero
        /// when the read drew nothing.
        columns: u16,
    }

    impl HistoryRead {
        /// The answer for a session that keeps no transcript.
        fn empty() -> Self {
            Self {
                rows: Vec::new(),
                total_lines: 0,
                offset_from_bottom: 0,
                reached_start: true,
                alternate_screen: false,
                columns: 0,
            }
        }
    }

    /// Read a session's history back as rendered rows rather than raw log
    /// lines, by replaying the tail of the log through an emulator.
    ///
    /// How far back a window of bytes reaches in rows depends entirely on what
    /// the agent writes — a full-screen redraw costs a screenful of bytes and
    /// moves the history along by nothing — so the render starts at a window of
    /// `least` bytes and widens until it holds the rows that were asked for, it
    /// has read the log from the start, or it has read `most`.
    /// How much of a log to replay for a page that deep, before any widening.
    ///
    /// The window used to be one size for every caller: whatever the deepest
    /// page anyone asks for needs, which is an attach seeding five thousand
    /// rows of scrollback. But a wait polling a session reads eighty rows once
    /// a round, and a screen read two hundred, and those paid the attach's
    /// window every time -- sixteen megabytes seeked to and fed through a fresh
    /// emulator, once a second, per waiting agent, to answer with a screen.
    ///
    /// So the guess is made from the page instead. It is only a guess, because
    /// what a row costs in the log is what the agent painted it with; the
    /// widening in [`render_history_file`] is what corrects it, and a page that
    /// comes back short is read again from four times as far back.
    fn seed_window(lines: usize, columns: u16, least: u64, most: u64) -> u64 {
        let most = most.max(1);
        u64::try_from(lines)
            .unwrap_or(u64::MAX)
            .saturating_mul(u64::from(columns.max(1)))
            .saturating_mul(SCROLLBACK_SEED_BYTES_PER_CELL)
            .clamp(least.max(1).min(most), most)
    }

    /// How far into a window to look for a byte it is safe to start reading at.
    ///
    /// A window opens at whatever byte the seek landed on, which is as likely
    /// to be the middle of an escape sequence as anywhere else. The bytes after
    /// the cut are not a sequence any more — the ESC that introduced them is
    /// behind the window — so a parser prints them, and a page came back with
    /// `38;2;136;136;136m` sitting in its oldest row as though the session had
    /// typed it. Starting instead at the next ESC or line feed throws away that
    /// fragment and begins somewhere a sequence can begin.
    ///
    /// Bounded so that a window into a stream with neither (a long run of plain
    /// text with no escapes) starts where it was going to start rather than
    /// hunting through the whole thing.
    const RESYNC_LIMIT: usize = 8 * 1024;

    /// Where in `file` a window beginning at `start` can safely be read from.
    fn resync_offset(file: &mut File, start: u64, end: u64) -> Result<u64> {
        if start == 0 {
            return Ok(start);
        }
        let reach = RESYNC_LIMIT.min(usize::try_from(end.saturating_sub(start)).unwrap_or(0));
        if reach == 0 {
            return Ok(start);
        }
        file.seek(SeekFrom::Start(start))?;
        let mut head = vec![0u8; reach];
        let read = read_fully(file, &mut head)?;
        let head = &head[..read];
        // Skip any leading UTF-8 continuation bytes so we never start mid-codepoint.
        let utf8_skip = head
            .iter()
            .take(3)
            .take_while(|&&byte| (byte & 0xc0) == 0x80)
            .count();
        let head = &head[utf8_skip..];
        let start = start + utf8_skip as u64;
        // Require a leading `[`, a CSI private marker (`?`, `<`, `=`, `>`), or
        // a `;` parameter separator so ordinary digit-prefixed text (`"12px"`)
        // is not misread as a severed CSI sequence.
        let from = usize::from(head.first() == Some(&b'['));
        let cut = head[from..]
            .iter()
            .position(|byte| !(0x30..=0x3f).contains(byte))
            .map(|at| at + from)
            .filter(|at| {
                *at > from
                    && (0x40..=0x7e).contains(&head[*at])
                    && (from == 1
                        || head[from..*at]
                            .iter()
                            .any(|b| matches!(b, b';' | b'?' | b'<' | b'=' | b'>')))
            });
        if let Some(at) = cut {
            return Ok(start + at as u64 + 1);
        }
        Ok(
            match head.iter().position(|byte| *byte == 0x1b || *byte == b'\n') {
                // Past the line feed, but *at* the escape: one is a boundary
                // between rows and the other is where a sequence begins.
                Some(at) if head[at] == b'\n' => start + at as u64 + 1,
                Some(at) => start + at as u64,
                None => start,
            },
        )
    }

    /// Fill `buffer` as far as the file goes, returning how much was read.
    fn read_fully(file: &mut File, buffer: &mut [u8]) -> Result<usize> {
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(filled)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_history_file(
        path: &Path,
        columns: u16,
        rows: u16,
        offset_from_bottom: usize,
        lines: usize,
        least: u64,
        most: u64,
        anchor: Anchor,
        full_screen: bool,
    ) -> Result<HistoryRead> {
        let mut file = File::open(path)
            .with_context(|| format!("failed to open history {}", path.display()))?;
        let end = file.metadata()?.len();
        let wanted = lines.max(1);
        let mut window = seed_window(wanted, columns, least, most);
        let mut reached: Option<usize> = None;
        loop {
            // Where the window opens, moved forward off any escape sequence the
            // seek landed in the middle of.
            let start = resync_offset(&mut file, end.saturating_sub(window), end)?;
            let prefix_modes = if start > 0 {
                file.seek(SeekFrom::Start(0))?;
                scan_terminal_modes(BufReader::new(&mut file).take(start)).unwrap_or_default()
            } else {
                TerminalModeSnapshot::default()
            };
            let mode_seed = prefix_modes.to_ansi_seed();
            // What width this window has to be replayed at, asked of the window
            // rather than assumed from the pane. A session is drawn at whatever
            // size the last client attached at, and history written wider than
            // that is not reflowed by a narrower replay: a program that
            // positions its text by absolute column has that text clamped onto
            // the last cell and destroyed. See `widest_column`.
            file.seek(SeekFrom::Start(start))?;
            let asked = widest_column(BufReader::new(&mut file).take(end - start))?;
            let replay_columns = columns.max(asked).min(REPLAY_COLUMNS_LIMIT);
            file.seek(SeekFrom::Start(start))?;
            let rendered = render_history_page_with_seed(
                &mode_seed,
                BufReader::new(&mut file).take(end - start),
                replay_columns,
                rows,
                offset_from_bottom,
                wanted,
                anchor,
            )?;
            let (page, total_lines, actual_offset) =
                (rendered.page, rendered.total, rendered.offset_from_bottom);
            // A page with nothing on it is not a picture of the screen, it is
            // a window that failed to draw one. An agent repainting in place
            // writes only what changed and puts the cursor back where it was,
            // so a window opening after the last full paint replays those moves
            // over a blank grid: it renders a screenful of blanks, and a
            // screenful is what the read is looking for, so it used to answer
            // with that and stop. A session then reads as empty to every agent
            // asking after it while a person is looking straight at its screen.
            //
            // Only where the window scrolled nothing off either, though. That
            // is what tells a window which reached nothing from a screen which
            // is genuinely blank -- a shell just after `clear` renders an empty
            // page over a scrollback that is full, and widening for that would
            // read the whole log back on every screen read.
            let barren = total_lines <= usize::from(rows.max(5)) && !page_has_content(&page);
            // Reaching the row that was asked for is not enough: the rows above
            // it have to be there too. A page that arrives short cannot be
            // scrolled through, and the request for the next one rounds back to
            // this same offset and asks for it again.
            let filled = !barren && total_lines.saturating_sub(actual_offset) >= wanted;
            // Widening is how the read reaches rows it has not seen yet, so a
            // window that quadrupled and came back holding no more of them has
            // reached every row the log has to give.
            //
            // Without this the only other way out is the ceiling, and an agent
            // that paints its screen in place always takes it: on the alternate
            // screen nothing ever scrolls off, so the render finds a screenful
            // however far back it reads and `filled` can never come true. That
            // is a hundred and twenty-eight megabytes seeked to and fed through
            // a fresh emulator to answer with that same screenful -- per screen
            // read, and once a second for every agent sitting in a wait.
            //
            // A barren window is the one case where finding no more rows says
            // nothing: it did not find the first screenful either, so there is
            // no screenful here to answer with and stopping only fixes the
            // blanks in place.
            //
            // And it is a read of the screen that may stop like this, or one
            // on the alternate screen, where nothing ever scrolls off. A page
            // of history on the primary screen is the dashboard paging back,
            // and a program that sat repainting its status in place for a while
            // - Claude Code thinking - wrote megabytes that added no rows on top
            // of rows that are still there to be read. Stopping inside them
            // answered with a screenful and said there was more, and the next
            // page, rounding back to the same offset, got the same screenful.
            let grid_rows = usize::from(rows.max(5));
            // When the user explicitly pages scrollback (`Anchor::Grid` with
            // `offset_from_bottom > 0`) and primary-screen output is known to
            // exist earlier in the log (`prefix_modes.primary_had_output`), do
            // not stop widening inside an alternate-screen tail before reaching
            // those primary rows (up to `most`). Conversely, a pure alt-screen
            // session with zero primary output before `start` has no older
            // scrollback anywhere in the file, so once widened or non-barren it
            // reports `reached_start: true` cleanly.
            let has_earlier_primary_rows = start > 0
                && prefix_modes.primary_had_output
                && anchor == Anchor::Grid
                && offset_from_bottom > 0
                && total_lines <= grid_rows;
            let may_stop = !has_earlier_primary_rows
                && (anchor == Anchor::Drawn || full_screen || rendered.alternate_screen);
            let widened_in_vain =
                may_stop && !barren && reached.is_some_and(|before| total_lines <= before);
            let pure_alt_no_scrollback = start > 0
                && prefix_modes.alternate_screen
                && !prefix_modes.primary_had_output
                && rendered.alternate_screen
                && !barren
                && total_lines <= grid_rows;
            if (actual_offset >= offset_from_bottom && filled)
                || widened_in_vain
                || pure_alt_no_scrollback
                || start == 0
                || window >= most
            {
                let ceiling_has_no_scrollback = window >= most && total_lines <= grid_rows;
                return Ok(HistoryRead {
                    rows: page,
                    total_lines,
                    offset_from_bottom: actual_offset,
                    reached_start: start == 0
                        || pure_alt_no_scrollback
                        || ceiling_has_no_scrollback,
                    alternate_screen: rendered.alternate_screen,
                    columns: replay_columns,
                });
            }
            reached = Some(total_lines);
            window = window.saturating_mul(4).min(most);
        }
    }

    fn read_history_file(
        path: &Path,
        total_lines: usize,
        rows: u16,
        offset_from_bottom: usize,
        lines: usize,
    ) -> Result<HistoryRead> {
        let scrollback = total_lines.saturating_sub(usize::from(rows));
        let actual_offset = offset_from_bottom.min(scrollback);
        let end = total_lines.saturating_sub(actual_offset);
        // A raw read walks the log from the top counting newlines, because the
        // line it is asked for is only findable that way. Asking for none of
        // them is asking how long the log is, and the answer is already in
        // hand: whatever the caller counted, which is an atomic and at most one
        // pass over an inherited log on a live session, and one pass read once
        // per process on a stopped one. Reading the file to say nothing back is
        // how the backup came to lift every byte of every session off the disk,
        // every five minutes, to learn a number per session.
        if lines == 0 {
            return Ok(HistoryRead {
                rows: Vec::new(),
                total_lines,
                offset_from_bottom: actual_offset,
                reached_start: true,
                alternate_screen: false,
                columns: 0,
            });
        }
        let start = end.saturating_sub(lines);
        let mut file = File::open(path)
            .with_context(|| format!("failed to open history {}", path.display()))?;
        // From whichever end of the log the page is nearer to. Counting
        // newlines from the top is the only way to find a line by its number,
        // but it costs every byte before it, and the page nearly always asked
        // for is the newest one - the bottom of a log that on this machine
        // reaches six hundred megabytes. That read walked all of it to hand
        // back the last few rows. Counted from the end instead, the same page
        // costs the rows it returns.
        let begin = match total_lines.saturating_sub(start) < end {
            true => line_start_from_the_end(&mut file, total_lines, start)?,
            false => None,
        };
        let mut line = match begin {
            Some(offset) => {
                file.seek(SeekFrom::Start(offset))?;
                start
            }
            // The log is shorter than it was said to be, so the page it holds
            // begins at the top. Rewound because looking may have moved it.
            None => {
                file.rewind()?;
                0
            }
        };
        let mut reader = BufReader::new(file);
        let mut output = Vec::new();
        let mut buffer = Vec::new();
        while line < end {
            buffer.clear();
            if reader.read_until(b'\n', &mut buffer)? == 0 {
                break;
            }
            if line >= start {
                output.extend_from_slice(&buffer);
            }
            line += 1;
        }
        Ok(HistoryRead {
            rows: output,
            total_lines,
            offset_from_bottom: actual_offset,
            // Raw reads count the whole log, so `total_lines` already measures
            // the session rather than the reach of one page.
            reached_start: true,
            alternate_screen: false,
            // A raw read hands back log lines rather than a drawn grid, so it
            // has no width of its own to report.
            columns: 0,
        })
    }

    /// Where line `start` begins, found by counting back from the end of the
    /// log rather than forward from the top of it.
    ///
    /// `None` for a log holding fewer lines than that, whose page begins at
    /// byte zero — either because the line asked for is the first one, or
    /// because the count handed in reaches past what is on the disk.
    ///
    /// This only buys anything from a log with newlines in it. A session that
    /// paints its screen rather than ending its lines can hold hundreds of
    /// megabytes between two of them, and one line is one line from either
    /// end; the read is bounded there by the line, not by the direction.
    fn line_start_from_the_end(
        file: &mut File,
        total_lines: usize,
        start: usize,
    ) -> Result<Option<u64>> {
        if start == 0 {
            return Ok(None);
        }
        // Line `start` begins just past the newline that ended the line before
        // it. Counting back from the end of the log, that is the `wanted`-th:
        // the last newline in the file ends the last line, so the one ending
        // line `start - 1` has every line from `start` on behind it.
        let wanted = total_lines.saturating_sub(start) + 1;
        let mut position = file.seek(SeekFrom::End(0))?;
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut seen = 0usize;
        while position > 0 {
            let span = position.min(buffer.len() as u64);
            position -= span;
            file.seek(SeekFrom::Start(position))?;
            let chunk = &mut buffer[..span as usize];
            file.read_exact(chunk)?;
            for (offset, byte) in chunk.iter().enumerate().rev() {
                if *byte != b'\n' {
                    continue;
                }
                seen += 1;
                if seen == wanted {
                    return Ok(Some(position + offset as u64 + 1));
                }
            }
        }
        Ok(None)
    }

    /// A capture a search can be put to: the session's id, the label to answer
    /// with, and the file holding what it said.
    type SearchableCapture = (String, String, PathBuf);

    /// How much filed capture a near search will read before it stops.
    ///
    /// A machine that has been running for months keeps several gigabytes of
    /// capture, and a search that reads all of it takes seconds - for a word
    /// that, nearly always, was said in a session still open or lately closed.
    /// So the near search is bounded by what it reads rather than by how many
    /// files it opens: one enormous capture is the same cost as a hundred small
    /// ones, and it is the bytes that make a caller wait.
    const SEARCH_POOL_BYTES: u64 = 512 * 1024 * 1024;

    /// Cut a set of filed captures down to the ones a near search reads, newest
    /// written first, and say how many were left behind.
    ///
    /// Recency is taken from the capture's own modification time rather than
    /// from the session record: it is one `stat` per file against reading the
    /// file itself, and it answers the question actually being asked - when
    /// something last happened in this session - for a session filed after a
    /// resume as truthfully as for one filed once.
    ///
    /// A capture that cannot be stat'd sorts oldest rather than being dropped,
    /// so a machine whose clock or filesystem is strange still searches, just
    /// in an order it did not choose.
    fn narrow_to_pool(captures: &mut Vec<SearchableCapture>, budget: u64) -> usize {
        let mut by_recency: Vec<(Option<SystemTime>, u64, SearchableCapture)> = captures
            .drain(..)
            .map(|capture| {
                let stat = fs::metadata(&capture.2).ok();
                let written = stat.as_ref().and_then(|stat| stat.modified().ok());
                let bytes = stat.as_ref().map(|stat| stat.len()).unwrap_or(0);
                (written, bytes, capture)
            })
            .collect();
        // Newest first, which puts the ones with no time at the back: nothing
        // sorts below every time there is, and reversing that leaves it last.
        by_recency.sort_by_key(|(written, ..)| Reverse(*written));
        let mut budget = budget;
        let mut skipped = 0usize;
        for (_, bytes, capture) in by_recency {
            // Charged after the fact, so the newest capture is always read even
            // if it alone is bigger than the whole budget. A pool that can come
            // back empty because one session wrote a lot is worse than one that
            // occasionally reads more than it meant to.
            match budget > 0 {
                true => {
                    budget = budget.saturating_sub(bytes);
                    captures.push(capture);
                }
                false => skipped += 1,
            }
        }
        skipped
    }

    /// How many captures are read at once when the whole machine is searched.
    ///
    /// The work is a byte scan over a file, so it wants more than one thread
    /// and nothing like one per session: the captures on a machine that has
    /// been running a while come to several gigabytes between them, and reading
    /// a hundred and seventy files at once only makes the disk seek.
    const SEARCH_READERS: usize = 8;

    /// Every named capture searched for the same word, answered in the order it
    /// was asked in.
    ///
    /// One thread per capture would be as many threads as the machine has ever
    /// held conversations, and one thread for all of them leaves a search of a
    /// multi-gigabyte machine reading files end to end while the caller waits.
    /// So a fixed few readers take the captures in turn.
    ///
    /// The answers are put back where they were asked from rather than in the
    /// order they finish, because the order captures are searched in is the
    /// order the caller listed them - live sessions first, then filed ones -
    /// and that is the order the answer reads best in.
    fn search_captures(
        captures: &[SearchableCapture],
        query: &str,
        max_matches: usize,
    ) -> Vec<Result<Vec<DaemonHistoryMatch>>> {
        let readers = SEARCH_READERS.min(captures.len());
        if readers <= 1 {
            return captures
                .iter()
                .map(|(_, _, path)| search_history_file(path, query, max_matches))
                .collect();
        }
        let mut found: Vec<Option<Result<Vec<DaemonHistoryMatch>>>> =
            (0..captures.len()).map(|_| None).collect();
        let next = AtomicUsize::new(0);
        let done = Mutex::new(Vec::new());
        thread::scope(|scope| {
            for _ in 0..readers {
                scope.spawn(|| {
                    loop {
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        let Some((_, _, path)) = captures.get(at) else {
                            return;
                        };
                        let matches = search_history_file(path, query, max_matches);
                        // The lock is taken to hand back an answer already
                        // arrived at, never to read a file under it.
                        done.lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((at, matches));
                    }
                });
            }
        });
        for (at, matches) in done
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            found[at] = Some(matches);
        }
        found
            .into_iter()
            .map(|matches| matches.unwrap_or_else(|| Ok(Vec::new())))
            .collect()
    }

    fn search_history_file(
        path: &Path,
        query: &str,
        max_matches: usize,
    ) -> Result<Vec<DaemonHistoryMatch>> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        // Whether every line has to be case folded properly to answer this
        // query, or whether the bytes can be read as they lie. Folding is a
        // fresh allocation per line, and a capture runs to hundreds of
        // megabytes: it costs about ten times what the byte scan does.
        let folding = query_needs_unicode_folding(&query);
        // A word can fall across the seam between one stretch of a line and the
        // next, so this much of the stretch before is searched again with the
        // one after. Folding can lengthen what it folds, so the seam is
        // measured generously rather than exactly.
        let seam_bytes = query.len().saturating_mul(4).min(SEARCH_LINE_CHUNK);
        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut buffer = Vec::new();
        let mut seam: Vec<u8> = Vec::new();
        let mut line_number = 0usize;
        let mut matches = Vec::new();
        // Whether this stretch carries on the line the last one held, and
        // whether that line has already been answered with. A line is reported
        // once however many stretches it takes to read.
        let mut continuing = false;
        let mut reported = false;
        while let Some(ended) = read_line_stretch(&mut reader, &mut buffer, SEARCH_LINE_CHUNK)? {
            if !continuing {
                line_number += 1;
                reported = false;
            }
            continuing = !ended;
            if !reported {
                let hit = search_stretch(&buffer, &query, folding) || {
                    !seam.is_empty() && {
                        seam.extend_from_slice(&buffer[..seam_bytes.min(buffer.len())]);
                        search_stretch(&seam, &query, folding)
                    }
                };
                // The text answered with is the stretch the word was found in,
                // which for a line that fits in one is the line itself.
                if hit && let Some(found) = history_match(&buffer, line_number) {
                    matches.push(found);
                    reported = true;
                    if matches.len() > max_matches {
                        matches.remove(0);
                    }
                }
            }
            seam.clear();
            if !ended {
                seam.extend_from_slice(&buffer[buffer.len().saturating_sub(seam_bytes)..]);
            }
        }
        Ok(matches)
    }

    /// Read the next stretch of a log line into `buffer`: at most `cap` bytes,
    /// or through the newline that ends the line, whichever comes first.
    ///
    /// `None` is the end of the file. `Some(true)` means the line ended inside
    /// what was read, `Some(false)` that it runs on into the next stretch.
    fn read_line_stretch(
        reader: &mut impl BufRead,
        buffer: &mut Vec<u8>,
        cap: usize,
    ) -> io::Result<Option<bool>> {
        buffer.clear();
        while buffer.len() < cap {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                // The end of the file ends the line it was in the middle of.
                return Ok(match buffer.is_empty() {
                    true => None,
                    false => Some(true),
                });
            }
            let room = (cap - buffer.len()).min(available.len());
            match available[..room].iter().position(|&byte| byte == b'\n') {
                Some(at) => {
                    buffer.extend_from_slice(&available[..=at]);
                    reader.consume(at + 1);
                    return Ok(Some(true));
                }
                None => {
                    buffer.extend_from_slice(&available[..room]);
                    reader.consume(room);
                }
            }
        }
        Ok(Some(false))
    }

    fn search_stretch(bytes: &[u8], query: &str, folding: bool) -> bool {
        match folding {
            true => String::from_utf8_lossy(bytes)
                .to_lowercase()
                .contains(query),
            false => line_contains_folded(bytes, query.as_bytes()),
        }
    }

    fn history_match(bytes: &[u8], line_number: usize) -> Option<DaemonHistoryMatch> {
        let text = String::from_utf8_lossy(bytes);
        let text = text
            .trim()
            .chars()
            .filter(|character| !character.is_control())
            .take(500)
            .collect::<String>();
        if text.is_empty() {
            return None;
        }
        let lower = text.to_lowercase();
        Some(DaemonHistoryMatch {
            recap: lower.contains("※ recap:")
                || lower.contains("※ recap：")
                || lower.starts_with("recap:"),
            line_number,
            text,
        })
    }

    /// Whether a query can only be answered by case folding the text it is
    /// matched against: it holds a letter outside ASCII whose shape changes
    /// with its case. A query written in ASCII folds byte for byte, and one
    /// written in a script that has no case - CJK, digits, punctuation, which
    /// lowercase to themselves - needs no folding at all. Those are the queries
    /// people type; the accented remainder keeps the slow, exact path.
    ///
    /// `query` is already lowercased.
    fn query_needs_unicode_folding(query: &str) -> bool {
        query.chars().any(|character| {
            !character.is_ascii() && character.to_uppercase().next() != Some(character)
        })
    }

    /// Whether `line` holds `needle`, matched byte for byte with ASCII letters
    /// folded. `needle` is already lowercased; see
    /// [`query_needs_unicode_folding`] for when this is the whole answer.
    fn line_contains_folded(line: &[u8], needle: &[u8]) -> bool {
        let Some(first) = needle.first().copied() else {
            return true;
        };
        let mut rest = line;
        while rest.len() >= needle.len() {
            let Some(offset) = rest
                .iter()
                .position(|byte| byte.eq_ignore_ascii_case(&first))
            else {
                return false;
            };
            rest = &rest[offset..];
            if rest.len() < needle.len() {
                return false;
            }
            if rest[..needle.len()]
                .iter()
                .zip(needle)
                .all(|(byte, wanted)| byte.eq_ignore_ascii_case(wanted))
            {
                return true;
            }
            rest = &rest[1..];
        }
        false
    }

    fn write_chunks(
        writer: &Arc<Mutex<UnixStream>>,
        stream_id: u32,
        request_id: u64,
        bytes: &[u8],
    ) -> Result<()> {
        for chunk in bytes.chunks(DATA_CHUNK_SIZE) {
            write_frame(writer, &Frame::data(stream_id, request_id, chunk, true))?;
        }
        Ok(())
    }

    fn tcp_listener_ports() -> Result<Vec<u16>> {
        #[cfg(target_os = "linux")]
        {
            let mut ports = BTreeSet::new();
            for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
                let table = match fs::read_to_string(path) {
                    Ok(table) => table,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("failed to read TCP listeners from {path}"));
                    }
                };
                collect_linux_tcp_listeners(&table, &mut ports);
            }
            Ok(ports.into_iter().collect())
        }
        #[cfg(not(target_os = "linux"))]
        {
            // The socket table is a Linux interface (/proc/net/tcp); macOS
            // keeps its listeners behind a different API this companion does
            // not read. An empty list would claim the machine is idle when the
            // feature never ran, so name the limitation and let the
            // port-forward form show it.
            bail!("listing TCP listeners is only supported on Linux companions")
        }
    }

    #[cfg(target_os = "linux")]
    fn collect_linux_tcp_listeners(table: &str, ports: &mut BTreeSet<u16>) {
        for line in table.lines().skip(1) {
            let mut fields = line.split_whitespace();
            let _slot = fields.next();
            let Some(local_address) = fields.next() else {
                continue;
            };
            let _remote_address = fields.next();
            if fields.next() != Some("0A") {
                continue;
            }
            let Some((_, port)) = local_address.rsplit_once(':') else {
                continue;
            };
            if let Ok(port) = u16::from_str_radix(port, 16)
                && port >= 1024
            {
                ports.insert(port);
            }
        }
    }

    fn write_response<W: Write>(
        writer: &Arc<Mutex<W>>,
        request_id: u64,
        response: &DaemonResponse,
    ) -> Result<()> {
        write_response_compressed(writer, request_id, response, false)
    }

    fn write_response_compressed<W: Write>(
        writer: &Arc<Mutex<W>>,
        request_id: u64,
        response: &DaemonResponse,
        compress: bool,
    ) -> Result<()> {
        write_frame(
            writer,
            &Frame::json_with_compression(FrameKind::Response, 0, request_id, response, compress)?,
        )
    }

    fn write_frame<W: Write>(writer: &Arc<Mutex<W>>, frame: &Frame) -> Result<()> {
        frame.write_to(
            &mut *writer
                .lock()
                .map_err(|_| anyhow!("daemon connection writer is poisoned"))?,
        )
    }

    pub fn bridge(paths: &DaemonPaths) -> Result<()> {
        let mut daemon = connect_or_start(paths)?;
        let mut outbound = daemon.try_clone()?;
        let forwarding = Arc::new(BridgeForwarding::default());
        // Both the daemon pump and every forwarded socket write here, so the
        // handle is shared and only ever written a whole frame at a time.
        let client = Arc::new(Mutex::new(io::stdout()));
        let input = {
            let forwarding = Arc::clone(&forwarding);
            let client = Arc::clone(&client);
            thread::spawn(move || -> Result<()> {
                let mut inbound = io::stdin().lock();
                let result = pump_client_frames(&mut inbound, &mut outbound, &forwarding, &client);
                // Release any forwarded socket still waiting on stream credit
                // the client will now never send.
                forwarding.flow.disconnect();
                let _ = outbound.shutdown(Shutdown::Write);
                result
            })
        };
        let mut buffer = vec![0; DATA_CHUNK_SIZE];
        let result = (|| -> Result<()> {
            loop {
                // A daemon that serves forwarding itself needs nothing from
                // this process but bytes, and staying out of the frames keeps
                // the bridge forward compatible with frames it predates.
                if forwarding.mode() == BridgeMode::Passthrough {
                    let read = daemon.read(&mut buffer)?;
                    if read == 0 {
                        return Ok(());
                    }
                    let mut client = client
                        .lock()
                        .map_err(|_| anyhow!("muxloomd bridge output is poisoned"))?;
                    client.write_all(&buffer[..read])?;
                    client.flush()?;
                    continue;
                }
                let Some(frame) = Frame::read_from(&mut daemon)? else {
                    return Ok(());
                };
                let frame = if frame.kind == FrameKind::Response
                    && forwarding.mode() == BridgeMode::Negotiating
                {
                    negotiate_bridge_capabilities(frame, &forwarding)
                } else {
                    frame
                };
                write_frame(&client, &frame)?;
            }
        })();
        forwarding.flow.disconnect();
        if result.is_ok() {
            input
                .join()
                .map_err(|_| anyhow!("muxloomd bridge input thread panicked"))??;
        }
        result
    }

    /// Which of the frames crossing this bridge it has to understand.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BridgeMode {
        /// The daemon has not answered the client's `Hello` yet, so whether it
        /// serves forwarding is still unknown.
        Negotiating,
        /// The daemon serves forwarding, so frames pass through as raw bytes.
        Passthrough,
        /// The daemon predates forwarding and this bridge serves it instead.
        Forwarding,
    }

    /// TCP forwarding served by the bridge process rather than by the daemon.
    ///
    /// Forwarding wants a socket and a byte pump, never any session state, so
    /// the bridge can serve it alone. Sometimes it must: a daemon that live
    /// sessions pin to an older generation never gains the capability, because
    /// the handover that would replace it stays deferred for exactly as long
    /// as those sessions run. Answering here keeps forwarding available
    /// against a daemon the client can neither use for it nor replace, and
    /// costs the running agents nothing.
    #[derive(Default)]
    struct BridgeForwarding {
        mode: AtomicU8,
        flow: StreamFlow,
        sockets: Mutex<HashMap<u32, TcpStream>>,
    }

    impl BridgeForwarding {
        fn mode(&self) -> BridgeMode {
            match self.mode.load(Ordering::Acquire) {
                1 => BridgeMode::Passthrough,
                2 => BridgeMode::Forwarding,
                _ => BridgeMode::Negotiating,
            }
        }

        /// Settle the mode before the `Hello` that decides it reaches the
        /// client, so the frames the client sends in reply are read in the
        /// mode its capabilities promised.
        fn settle(&self, mode: BridgeMode) {
            self.mode.store(
                match mode {
                    BridgeMode::Negotiating => 0,
                    BridgeMode::Passthrough => 1,
                    BridgeMode::Forwarding => 2,
                },
                Ordering::Release,
            );
        }

        fn owns(&self, stream_id: u32) -> bool {
            self.sockets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&stream_id)
        }

        fn close(&self, stream_id: u32) {
            let socket = self
                .sockets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&stream_id);
            if let Some(socket) = socket {
                let _ = socket.shutdown(Shutdown::Both);
            }
            self.flow.close(stream_id);
        }
    }

    /// Pass the daemon's `Hello` on to the client, claiming the forwarding
    /// capabilities this bridge serves when the daemon does not serve them.
    fn negotiate_bridge_capabilities(frame: Frame, forwarding: &BridgeForwarding) -> Frame {
        let Ok(DaemonResponse::Hello {
            daemon_version,
            protocol_version,
            pid,
            mut capabilities,
            daemon_generation,
        }) = frame.decode_json::<DaemonResponse>()
        else {
            return frame;
        };
        if capabilities.iter().any(|it| it == FORWARD_CAPABILITY) {
            forwarding.settle(BridgeMode::Passthrough);
            return frame;
        }
        capabilities.push(FORWARD_CAPABILITY.into());
        if !capabilities.iter().any(|it| it == LISTENERS_CAPABILITY) {
            capabilities.push(LISTENERS_CAPABILITY.into());
        }
        let supplemented = Frame::json(
            FrameKind::Response,
            frame.stream_id,
            frame.request_id,
            &DaemonResponse::Hello {
                daemon_version: daemon_version.clone(),
                protocol_version,
                pid,
                capabilities,
                daemon_generation,
            },
        );
        match supplemented {
            Ok(supplemented) => {
                forwarding.settle(BridgeMode::Forwarding);
                eprintln!(
                    "muxloomd bridge serves TCP forwarding for daemon {daemon_version}, which predates it"
                );
                supplemented
            }
            // Nothing here is worth failing the whole connection over: without
            // the capability the client simply reports forwarding unavailable,
            // exactly as it did before.
            Err(error) => {
                eprintln!("muxloomd bridge could not offer TCP forwarding: {error:#}");
                frame
            }
        }
    }

    fn pump_client_frames<R: Read, D: Write, W: Write + Send + 'static>(
        inbound: &mut R,
        daemon: &mut D,
        forwarding: &Arc<BridgeForwarding>,
        client: &Arc<Mutex<W>>,
    ) -> Result<()> {
        loop {
            if forwarding.mode() == BridgeMode::Passthrough {
                io::copy(inbound, daemon)?;
                return Ok(());
            }
            let Some(frame) = Frame::read_from(inbound)? else {
                return Ok(());
            };
            if !serve_bridge_frame(&frame, forwarding, client)? {
                frame.write_to(daemon)?;
            }
        }
    }

    /// Serve a client frame that belongs to forwarding this bridge took on,
    /// reporting whether it was answered here instead of at the daemon.
    fn serve_bridge_frame<W: Write + Send + 'static>(
        frame: &Frame,
        forwarding: &Arc<BridgeForwarding>,
        client: &Arc<Mutex<W>>,
    ) -> Result<bool> {
        if forwarding.mode() != BridgeMode::Forwarding {
            return Ok(false);
        }
        match frame.kind {
            FrameKind::OpenStream => {
                let Ok(OpenStream::Tcp { host, port }) = frame.decode_json::<OpenStream>() else {
                    return Ok(false);
                };
                open_bridge_tcp(frame, forwarding, client, &host, port)?;
                Ok(true)
            }
            FrameKind::Request => {
                if !matches!(
                    frame.decode_json::<DaemonRequest>(),
                    Ok(DaemonRequest::ListTcpListeners)
                ) {
                    return Ok(false);
                }
                let response = match tcp_listener_ports() {
                    Ok(ports) => DaemonResponse::TcpListeners { ports },
                    Err(error) => DaemonResponse::Error {
                        message: error.to_string(),
                    },
                };
                write_response(client, frame.request_id, &response)?;
                Ok(true)
            }
            FrameKind::Data => {
                if !forwarding.owns(frame.stream_id) {
                    return Ok(false);
                }
                let payload = frame.decoded_payload()?;
                let written = {
                    let mut sockets = forwarding
                        .sockets
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match sockets.get_mut(&frame.stream_id) {
                        Some(socket) => socket.write_all(&payload).is_ok(),
                        None => return Ok(false),
                    }
                };
                // One forwarded connection going away must not take the bridge
                // — and with it every session on this machine — down with it.
                if !written {
                    forwarding.close(frame.stream_id);
                    write_frame(
                        client,
                        &Frame::new(FrameKind::CloseStream, frame.stream_id, 0, vec![]),
                    )?;
                }
                Ok(true)
            }
            FrameKind::WindowUpdate => {
                if !forwarding.owns(frame.stream_id) {
                    return Ok(false);
                }
                forwarding.flow.add(frame.stream_id, frame.window_credit()?);
                Ok(true)
            }
            FrameKind::CloseStream => {
                if !forwarding.owns(frame.stream_id) {
                    return Ok(false);
                }
                forwarding.close(frame.stream_id);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// How long a forwarded connection may spend reaching its far end before
    /// the client that asked for it is told no. The connect is made on the
    /// frame loop that reads that client, so waiting out the operating
    /// system's own patience -- over a minute for an address that answers
    /// nothing at all -- holds up that client's heartbeats, its window updates
    /// and every request queued behind it for the whole of it.
    const FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

    /// Reach `host:port` inside `budget`, trying each address the name resolves
    /// to and spending the one budget across all of them rather than granting
    /// each its own.
    fn connect_forward_within(host: &str, port: u16, budget: Duration) -> io::Result<TcpStream> {
        let deadline = Instant::now() + budget;
        let mut refusal = None;
        for address in (host, port).to_socket_addrs()? {
            // Never zero: a zero timeout is rejected outright, which would
            // turn a spent budget into an error about the argument rather
            // than about the address.
            let left = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            match TcpStream::connect_timeout(&address, left) {
                Ok(socket) => return Ok(socket),
                Err(error) => refusal = Some(error),
            }
        }
        Err(refusal.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no address for {host}:{port}"),
            )
        }))
    }

    fn connect_forward(host: &str, port: u16) -> io::Result<TcpStream> {
        connect_forward_within(host, port, FORWARD_CONNECT_TIMEOUT)
    }

    fn open_bridge_tcp<W: Write + Send + 'static>(
        frame: &Frame,
        forwarding: &Arc<BridgeForwarding>,
        client: &Arc<Mutex<W>>,
        host: &str,
        port: u16,
    ) -> Result<()> {
        let socket = match connect_forward(host, port) {
            Ok(socket) => socket,
            Err(error) => {
                return write_stream_error(
                    client,
                    frame,
                    format!("cannot connect to {host}:{port}: {error}"),
                );
            }
        };
        socket.set_nodelay(true)?;
        let reader = socket.try_clone()?;
        forwarding
            .sockets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(frame.stream_id, socket);
        write_stream_opened(client, frame, None)?;
        forwarding.flow.open(frame.stream_id);
        let client = Arc::clone(client);
        let forwarding = Arc::clone(forwarding);
        let stream_id = frame.stream_id;
        thread::spawn(move || {
            if let Err(error) = stream_tcp(&client, &forwarding.flow, stream_id, reader) {
                eprintln!("muxloomd bridge TCP stream {stream_id} failed: {error:#}");
            }
            forwarding.close(stream_id);
        });
        Ok(())
    }

    /// How long a cold start may take before the caller gives up on it. A
    /// machine under load — a CI runner compiling and testing at once — can
    /// spend seconds only on exec'ing a large unoptimized binary, and giving
    /// up early sends the launch down the legacy fallback for no reason.
    const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(20);

    /// How long a superseded daemon may go on deferring before the build that
    /// asked stops waiting and takes its place.
    ///
    /// A handover is a request, and everything that decides how it is answered
    /// runs inside the daemon being replaced — which is, by definition, the
    /// older build. So every improvement to the answer arrives too late for
    /// the daemons that need it: one from before [`spawn_retirement_watcher`]
    /// refuses outright while more than one client is attached, and on a
    /// machine with agents on it there always is one, because every SSH bridge
    /// holds a connection open. Left to cooperation alone such a daemon serves
    /// forever, the machine reads as outdated for the rest of its life, and
    /// the only way out is the user pressing the forced-update key.
    ///
    /// So the patience lives on this side too, where the *new* build runs: ask,
    /// wait longer than a daemon that can retire itself would ever need, then
    /// stop it. Nothing is lost by that — the keepers own the sessions and the
    /// next generation adopts them — beyond the connections of clients that
    /// already know how to make new ones.
    const HANDOVER_PATIENCE: Duration = Duration::from_secs(10 * 60);

    pub fn connect_or_start(paths: &DaemonPaths) -> Result<UnixStream> {
        if let Ok(mut stream) = UnixStream::connect(&paths.socket) {
            if generation_is_current_after_settling(paths) {
                forget_handover_ask(paths);
                return Ok(stream);
            }
            match prepare_atomic_handover(&mut stream) {
                // The ask itself broke, rather than being answered. The daemon
                // hung up mid-request because it is already draining, or it
                // could not read the frame at all — which is what a protocol
                // version this build does not share looks like from the far
                // side. Both were fatal here, so the error went back to the
                // caller and the lines below never ran: the machine kept a
                // daemon nobody could finish a sentence with, and the build
                // that would have replaced it never started. Neither case is
                // a reason to fail. Ask for a fresh connection — one that
                // comes back is a daemon still serving, and one that does not
                // is a daemon nobody can use — and where nothing comes back,
                // clear what is left of it and start.
                Err(error) => {
                    crate::debug::log(
                        "daemon",
                        format!("the running daemon could not be asked to hand over: {error:#}"),
                    );
                    drop(stream);
                    if let Ok(stream) = UnixStream::connect(&paths.socket) {
                        return Ok(stream);
                    }
                    let _ = stop_running_daemon(paths);
                    forget_handover_ask(paths);
                }
                // Deferred: a daemon that knows the request means to stand
                // down as soon as nothing would be lost. Give it that time,
                // and take its place if it never does.
                Ok(Some(false)) => {
                    if !handover_is_overdue(paths) {
                        return Ok(stream);
                    }
                    drop(stream);
                    if !take_the_place_of_the_running_daemon(paths)
                        && let Ok(stream) = UnixStream::connect(&paths.socket)
                    {
                        return Ok(stream);
                    }
                }
                Ok(Some(true)) => {
                    drop(stream);
                    wait_for_daemon_stop(paths)?;
                    forget_handover_ask(paths);
                }
                // Too old to know the request at all. Handing over used to
                // want an idle daemon, which a machine with agents on it never
                // is, so the same patience decides the rest.
                Ok(None) => {
                    if daemon_is_idle_for_handover(&mut stream).unwrap_or(false) {
                        drop(stream);
                        stop_running_daemon(paths)?;
                        forget_handover_ask(paths);
                    } else {
                        if !handover_is_overdue(paths) {
                            return Ok(stream);
                        }
                        drop(stream);
                        if !take_the_place_of_the_running_daemon(paths)
                            && let Ok(stream) = UnixStream::connect(&paths.socket)
                        {
                            return Ok(stream);
                        }
                    }
                }
            }
        }
        if a_daemon_is_serving(paths) {
            bail!("muxloomd is running but its socket is not accessible");
        }
        paths.prepare()?;
        spawn_background(paths)?;
        let deadline = Instant::now() + DAEMON_START_TIMEOUT;
        loop {
            match UnixStream::connect(&paths.socket) {
                Ok(stream) => return Ok(stream),
                Err(error) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(50));
                    let _ = error;
                }
                Err(error) => {
                    // The daemon writes why it could not serve into its own
                    // log and then exits. Carry the end of it up with the
                    // connection error, which on its own says only that
                    // nothing was listening.
                    let tail = log_tail(&paths.log, 20);
                    return Err(error).with_context(|| {
                        format!(
                            "muxloomd did not start at {} within {}s{tail}",
                            paths.socket.display(),
                            DAEMON_START_TIMEOUT.as_secs()
                        )
                    });
                }
            }
        }
    }

    /// A daemon binds its socket a moment before it stamps its generation, so
    /// a client that connects in between reads a missing or superseded stamp
    /// and puts a daemon that just started through a handover it does not
    /// need. Look once more before believing the stamp.
    /// How long a stamp that reads as superseded is given to turn out to be a
    /// daemon still writing it.
    const GENERATION_SETTLE: Duration = Duration::from_millis(100);

    /// The running stamp this process has already waited out. Settling asks
    /// whether a stamp that reads as old is a daemon still starting, and that
    /// is a question about one particular stamp: asking it again on every
    /// request cost a tenth of a second a time for the whole of a deferred
    /// handover, which on a machine with agents attached is minutes.
    static SETTLED_GENERATION: OnceLock<Mutex<Option<String>>> = OnceLock::new();

    fn generation_is_current_after_settling(paths: &DaemonPaths) -> bool {
        if running_generation_is_current(paths) {
            return true;
        }
        let settled = SETTLED_GENERATION.get_or_init(|| Mutex::new(None));
        // No stamp at all is a daemon that has not written one yet, which is
        // the very case the wait is for and never an answer to remember.
        let running = fs::read_to_string(&paths.generation).unwrap_or_default();
        if !running.trim().is_empty()
            && settled
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_deref()
                == Some(running.as_str())
        {
            return false;
        }
        thread::sleep(GENERATION_SETTLE);
        if running_generation_is_current(paths) {
            return true;
        }
        if let Ok(stamp) = fs::read_to_string(&paths.generation)
            && !stamp.trim().is_empty()
        {
            *settled
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stamp);
        }
        false
    }

    /// The end of the daemon's log, phrased to sit inside an error message.
    /// Empty when there is nothing to read, so the error reads normally.
    fn log_tail(path: &Path, lines: usize) -> String {
        let Ok(text) = fs::read_to_string(path) else {
            return String::new();
        };
        let tail = text
            .lines()
            .rev()
            .take(lines)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        if tail.trim().is_empty() {
            return String::new();
        }
        format!("; the daemon log ends with: {tail}")
    }

    fn spawn_background(paths: &DaemonPaths) -> Result<()> {
        let executable = std::env::current_exe().context("failed to find muxloomd executable")?;
        let log = open_log(&paths.log)?;
        let error_log = log.try_clone()?;
        // Resolve the user's real home before scrubbing session variables so a
        // daemon started from inside a profiled agent (where HOME points at
        // `<state>/profiles/<name>`) never inherits the profile sandbox as its
        // own HOME.
        let real_home = crate::config::real_home_dir_option();
        let mut command = Command::new(executable);
        // The daemon outlives whoever started it, and that is often an agent.
        scrub_inherited_session(&mut command);
        command.env_remove(crate::profiles::AGY_FORCE_FILE_TOKEN_STORAGE_ENV);
        if let Some(real_home) = real_home {
            command.env("HOME", real_home);
        }
        command
            .arg("serve")
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(error_log));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().context("failed to start muxloomd")?;
        Ok(())
    }

    fn daemon_process_alive(paths: &DaemonPaths) -> bool {
        let Ok(pid) = fs::read_to_string(&paths.pid) else {
            return false;
        };
        let Ok(pid) = pid.trim().parse::<i32>() else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        let result = unsafe { libc::kill(pid, 0) };
        result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    /// Whether to ask the daemon already running to make way for this build.
    ///
    /// Never for one that outranks it. Two builds that each believe they are
    /// the current one would otherwise take turns retiring each other for as
    /// long as both are in use, and every turn costs every attached client its
    /// connection.
    fn should_replace_generation(running: &str) -> bool {
        generation_makes_way(running, &current_generation())
    }

    /// The comparison itself, with both stamps spelled out.
    ///
    /// Rank decides it, and equal rank does not hand over. That last part is
    /// the whole of a bug worth spelling out: a machine runs the controller and
    /// the companion beside it, cut from one commit and ranking equal, and they
    /// are two different files. While any difference in the stamp was enough,
    /// every dashboard round retired the daemon the MCP servers had started and
    /// every MCP call retired the one the dashboard started back — hundreds of
    /// handovers in a day on one ordinary machine, each of them dropping every
    /// client's connection and throwing away everything the daemon had worked
    /// out about the sessions it was holding.
    ///
    /// The exception is the build nobody numbered. `cargo build` stamps
    /// `local:local` whatever it compiled, so between two hand-made builds the
    /// rank says nothing at all and the copy on disk is the only thing that
    /// tells yesterday's source from today's — which is exactly what a
    /// developer rebuilding means to happen. Two copies are only comparable
    /// when they are copies of the same file, so that case asks for the name
    /// as well: a `muxloom` and a `muxloomd` compiled from one tree are no more
    /// each other's rebuild than the installed pair are.
    fn generation_makes_way(running: &str, current: &str) -> bool {
        if running.trim() == current.trim() {
            return false;
        }
        match (generation_rank(running), generation_rank(current)) {
            (Some(running_rank), Some(current_rank)) => {
                let rebuilt_in_place = running_rank.height == u64::MAX
                    && current_rank.height == u64::MAX
                    && stamped_executable_name(running).is_some()
                    && stamped_executable_name(running) == stamped_executable_name(current);
                match rebuilt_in_place {
                    true => running_rank <= current_rank,
                    false => running_rank < current_rank,
                }
            }
            // Nothing legible to order them by, so fall back to what this did
            // before there was an order: any difference is a handover.
            _ => true,
        }
    }

    fn running_generation_is_current(paths: &DaemonPaths) -> bool {
        match fs::read_to_string(&paths.generation) {
            Ok(running) => !should_replace_generation(&running),
            // No stamp at all: either a daemon from before they existed, or one
            // that has not finished starting. Settling tells them apart.
            Err(_) => false,
        }
    }

    /// Whether this build outranks the one running, which is the only case
    /// that justifies stopping a daemon that will not step aside on its own.
    ///
    /// The whole rank, not the version alone. Comparing versions meant a fleet
    /// on nightlies could never escalate: every build between two releases
    /// carries one version number, so a daemon six weeks behind read as an
    /// equal, the patience clock never started, and the only way past a daemon
    /// that kept deferring was somebody pressing the forced-update key on each
    /// machine in turn.
    ///
    /// Strictly outranks, and that is what keeps this from turning into a
    /// fight. Equal rank never forces, so two builds of one commit leave each
    /// other alone; and where one does outrank the other the ordering is the
    /// same on both sides, so the lower one reads the higher as current and
    /// does not ask at all. A build made by hand sits above every numbered
    /// build of its version and can retire an installed release, which is what
    /// somebody who just compiled it meant to happen; the release cannot do it
    /// back.
    fn outranks_running_generation(running: &str) -> bool {
        match (
            generation_rank(running),
            generation_rank(&current_generation()),
        ) {
            (Some(running), Some(current)) => running < current,
            // Nothing legible to order it by: a stamp from before there were
            // any, which every build since outranks.
            (None, _) => true,
            _ => false,
        }
    }

    /// How long this build has been asking the daemon now running to make way,
    /// recording the ask when it is the first one. `None` when the running
    /// generation is not one this build may force out at all.
    ///
    /// The ask outlives the process that makes it: a bridge is remade whenever
    /// the controller reconnects, and an MCP call opens and closes a connection
    /// of its own, so no one client is around long enough to keep count. The
    /// state directory is, and the daemon it describes is the one serving it.
    fn handover_ask_age(paths: &DaemonPaths) -> Option<Duration> {
        let running = fs::read_to_string(&paths.generation).unwrap_or_default();
        let running = running.trim();
        if !outranks_running_generation(running) {
            return None;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis() as u64;
        let asked_at = fs::read_to_string(&paths.handover)
            .ok()
            .and_then(|noted| {
                // Trim only trailing line endings — `str::trim()` would strip
                // the leading `\t` when `running` is empty (a pre-generation
                // daemon), preventing `handover_is_overdue` from ever firing.
                let (generation, since) = noted.trim_end_matches(['\r', '\n']).rsplit_once('\t')?;
                (generation == running).then(|| since.trim().parse::<u64>().ok())?
            })
            // A clock that moved backwards would otherwise hold the ask open
            // forever; treat it as a fresh one.
            .filter(|asked_at| *asked_at <= now);
        match asked_at {
            Some(asked_at) => Some(Duration::from_millis(now - asked_at)),
            None => {
                let _ = fs::write(&paths.handover, format!("{running}\t{now}"));
                Some(Duration::ZERO)
            }
        }
    }

    fn handover_is_overdue(paths: &DaemonPaths) -> bool {
        handover_ask_age(paths).is_some_and(|age| age >= HANDOVER_PATIENCE)
    }

    fn forget_handover_ask(paths: &DaemonPaths) {
        let _ = fs::remove_file(&paths.handover);
    }

    /// Stop a superseded daemon that has had long enough to stand down by
    /// itself and has not, so this build can serve in its place.
    ///
    /// Best effort, and deliberately so: if it cannot be stopped the caller
    /// goes on using it, which is exactly what it would have done anyway.
    fn take_the_place_of_the_running_daemon(paths: &DaemonPaths) -> bool {
        eprintln!(
            "muxloomd {} is taking over from a daemon that has deferred the handover for {} minutes; its sessions keep running",
            env!("CARGO_PKG_VERSION"),
            HANDOVER_PATIENCE.as_secs() / 60
        );
        match stop_running_daemon(paths) {
            Ok(()) => {
                forget_handover_ask(paths);
                true
            }
            Err(error) => {
                eprintln!("muxloomd could not stop the daemon it is replacing: {error:#}");
                false
            }
        }
    }

    fn prepare_atomic_handover(stream: &mut UnixStream) -> Result<Option<bool>> {
        const REQUEST_ID: u64 = u64::MAX - 3;
        Frame::json(
            FrameKind::Request,
            0,
            REQUEST_ID,
            &DaemonRequest::PrepareHandover,
        )?
        .write_to(stream)?;
        loop {
            let frame =
                Frame::read_from(stream)?.context("daemon closed during handover request")?;
            if frame.kind != FrameKind::Response || frame.request_id != REQUEST_ID {
                continue;
            }
            return Ok(match frame.decode_json::<DaemonResponse>()? {
                DaemonResponse::HandoverReady => Some(true),
                DaemonResponse::HandoverDeferred => Some(false),
                DaemonResponse::Error { .. } => None,
                response => bail!("unexpected handover response: {response:?}"),
            });
        }
    }

    fn daemon_is_idle_for_handover(stream: &mut UnixStream) -> Result<bool> {
        const STATUS_REQUEST: u64 = u64::MAX - 1;
        const SESSIONS_REQUEST: u64 = u64::MAX - 2;
        Frame::json(
            FrameKind::Request,
            0,
            STATUS_REQUEST,
            &DaemonRequest::Status,
        )?
        .write_to(stream)?;
        Frame::json(
            FrameKind::Request,
            0,
            SESSIONS_REQUEST,
            // Only what is running: the archive is all dead and archived
            // already, so it can only add weight to the answer.
            &DaemonRequest::ListSessions {
                live_only: true,
                only: None,
            },
        )?
        .write_to(stream)?;
        let mut sole_client = None;
        let mut no_live_sessions = None;
        while sole_client.is_none() || no_live_sessions.is_none() {
            let frame = Frame::read_from(stream)?.context("daemon closed during handover probe")?;
            if frame.kind != FrameKind::Response {
                continue;
            }
            match frame.request_id {
                STATUS_REQUEST => match frame.decode_json::<DaemonResponse>()? {
                    DaemonResponse::Status { clients, .. } => sole_client = Some(clients <= 1),
                    DaemonResponse::Error { message } => bail!(message),
                    response => bail!("unexpected handover status response: {response:?}"),
                },
                SESSIONS_REQUEST => match frame.decode_json::<DaemonResponse>()? {
                    DaemonResponse::Sessions { sessions } => {
                        no_live_sessions = Some(
                            sessions
                                .iter()
                                .all(|session| session.dead || session.archived),
                        )
                    }
                    DaemonResponse::Error { message } => bail!(message),
                    response => bail!("unexpected handover sessions response: {response:?}"),
                },
                _ => {}
            }
        }
        Ok(sole_client == Some(true) && no_live_sessions == Some(true))
    }

    /// Stop the daemon serving these paths, and say what happened.
    ///
    /// Sessions are not part of this: their keepers own them, keep writing
    /// their histories, and are adopted by whichever daemon serves next — the
    /// one the first client to ask for something starts. This is the way out
    /// of the one case generations will not decide by themselves. A build only
    /// asks for the place of one it outranks, so a deliberate downgrade leaves
    /// the newer daemon serving until something stops it, and this is that
    /// something.
    pub fn stop(paths: &DaemonPaths) -> Result<()> {
        if !a_daemon_is_serving(paths) {
            println!("muxloomd is not running");
            return Ok(());
        }
        stop_running_daemon(paths)?;
        println!("muxloomd stopped; its sessions keep running and the next one adopts them");
        Ok(())
    }

    fn stop_running_daemon(paths: &DaemonPaths) -> Result<()> {
        // Nothing is serving, so the pid file is what a daemon that died
        // without clearing up left behind and the number in it is nobody's
        // business of muxloom's to signal. Sweep up instead: this used to
        // report a daemon stopped after sending a stranger a SIGTERM.
        if !a_daemon_is_serving(paths) {
            let _ = fs::remove_file(&paths.socket);
            let _ = fs::remove_file(&paths.pid);
            return Ok(());
        }
        let pid = fs::read_to_string(&paths.pid)
            .context("muxloomd has no pid file")?
            .trim()
            .parse::<i32>()
            .context("muxloomd pid is invalid")?;
        if pid <= 0 {
            bail!("muxloomd pid is invalid: {pid}");
        }
        let result = unsafe { libc::kill(pid, libc::SIGTERM) };
        if result != 0 {
            return Err(io::Error::last_os_error()).context("failed to stop muxloomd");
        }
        wait_for_daemon_stop_saying(paths, "muxloomd did not stop")
    }

    fn wait_for_daemon_stop(paths: &DaemonPaths) -> Result<()> {
        wait_for_daemon_stop_saying(
            paths,
            "muxloomd did not stop after accepting generation handover",
        )
    }

    /// Wait for the daemon to be gone, then clear away what it left.
    ///
    /// Gone by the lock, not by the pid: a daemon that has exited and not yet
    /// been reaped by the client that started it still answers `kill(pid, 0)`,
    /// so waiting on the number alone timed out on a daemon that had already
    /// stopped and turned an ordinary handover into a failed call.
    fn wait_for_daemon_stop_saying(paths: &DaemonPaths, complaint: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while a_daemon_is_serving(paths) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        if a_daemon_is_serving(paths) {
            bail!("{complaint}");
        }
        let _ = fs::remove_file(&paths.socket);
        let _ = fs::remove_file(&paths.pid);
        Ok(())
    }

    fn open_log(path: &Path) -> Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open {}", path.display()))
    }

    pub fn request_status(paths: &DaemonPaths) -> Result<DaemonResponse> {
        let mut stream = connect_or_start(paths)?;
        Frame::json(FrameKind::Request, 0, 1, &DaemonRequest::Status)?.write_to(&mut stream)?;
        loop {
            let frame = Frame::read_from(&mut stream)?.context("muxloomd closed before status")?;
            if frame.kind == FrameKind::Response && frame.request_id == 1 {
                return frame.decode_json();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_fleet_comes_down_deepest_first_and_stops_at_its_own_edge() {
            let link =
                |id: &str, parent: Option<&str>| (id.to_string(), parent.map(str::to_string));
            let parentage = [
                link("master", None),
                link("child-b", Some("master")),
                link("child-a", Some("master")),
                link("grandchild", Some("child-a")),
                link("great-grandchild", Some("grandchild")),
                // Another master's work, and a child of it: neither is under
                // the fleet being walked.
                link("stranger", None),
                link("stranger-child", Some("stranger")),
                // A child of a child that was itself put down long ago: the
                // archive is walked too, or this one would be stranded.
                link("late-child", Some("child-b")),
            ];

            let order = fleet_under(&parentage, "master");
            assert_eq!(
                order,
                vec![
                    "great-grandchild",
                    "grandchild",
                    "late-child",
                    "child-a",
                    "child-b",
                ],
                "deepest generation first, each generation in id order"
            );

            // Walking from the middle takes only what hangs off the middle.
            assert_eq!(
                fleet_under(&parentage, "child-a"),
                vec!["great-grandchild", "grandchild"]
            );
            // A session with nothing under it takes nothing with it.
            assert!(fleet_under(&parentage, "stranger-child").is_empty());
            // A session nobody here has heard of has no fleet, not an error.
            assert!(fleet_under(&parentage, "elsewhere").is_empty());
        }

        #[test]
        fn a_parent_link_that_points_back_up_its_own_chain_still_terminates() {
            let link =
                |id: &str, parent: Option<&str>| (id.to_string(), parent.map(str::to_string));
            // A rewritten link left a ring: master -> child -> grandchild ->
            // child. Every session in it is closed once and the walk ends.
            let parentage = [
                link("child", Some("master")),
                link("grandchild", Some("child")),
                link("child", Some("grandchild")),
                // And one pointing straight back at the root.
                link("loop-to-root", Some("grandchild")),
                link("master", Some("loop-to-root")),
            ];
            let order = fleet_under(&parentage, "master");
            assert_eq!(order, vec!["loop-to-root", "grandchild", "child"]);
            assert!(
                !order.contains(&"master".to_string()),
                "the root is closed by its caller, not by the walk"
            );
        }

        /// The bytes a seek lands in the middle of are not text, and must not
        /// be read as text.
        #[test]
        fn a_page_does_not_show_the_tail_of_a_sequence_the_seek_cut() {
            let root = std::env::temp_dir().join(format!(
                "muxloom-cut-{}-{}",
                std::process::id(),
                now_ms()
            ));
            fs::create_dir_all(&root).unwrap();
            let path = root.join("cut.ansi");
            // A window of exactly 24 bytes will open inside the colour
            // sequence, whose parameters would otherwise be printed.
            let colour = "\x1b[38;2;136;136;136m";
            let log = format!("older\r\n{colour}kept\r\n");
            fs::write(&path, &log).unwrap();
            let window = 24u64;
            let opens_at = log.len() as u64 - window;
            assert!(
                (7..7 + colour.len() as u64).contains(&opens_at),
                "the window has to open inside the sequence to test anything: {opens_at}"
            );

            let read =
                render_history_file(&path, 40, 5, 0, 4, window, window, Anchor::Drawn, false)
                    .unwrap();
            let text = String::from_utf8_lossy(&read.rows).to_string();
            assert!(
                text.contains("kept"),
                "the words after the cut survive: {text:?}"
            );
            assert!(
                !text.contains("136;136;136m") && !text.contains("38;2"),
                "the cut sequence must not be read as text: {text:?}"
            );

            fs::remove_dir_all(&root).ok();
        }

        #[test]
        fn a_window_opens_where_a_sequence_can_begin_rather_than_inside_one() {
            let root = std::env::temp_dir().join(format!(
                "muxloom-resync-{}-{}",
                std::process::id(),
                now_ms()
            ));
            fs::create_dir_all(&root).unwrap();
            let path = root.join("cut.ansi");
            // A colour sequence, then a word. A window opening inside that
            // sequence would print the rest of it as though the session had
            // typed it.
            fs::write(&path, "abc\x1b[38;2;136;136;136mword\n").unwrap();
            let mut file = File::open(&path).unwrap();
            let end = file.metadata().unwrap().len();

            // Landing inside the sequence resumes just past its final byte,
            // so the sequence is lost and the word after it is not.
            assert_eq!(resync_offset(&mut file, 6, end).unwrap(), 22);
            // Landing on plain text moves to where a sequence can begin.
            assert_eq!(resync_offset(&mut file, 1, end).unwrap(), 3);
            // Landing in the word after it finds no sequence to step over, so
            // it opens past the line feed: a boundary between rows.
            assert_eq!(resync_offset(&mut file, 24, end).unwrap(), end);
            // The beginning of the log is already a place a sequence can
            // begin, and is never moved.
            assert_eq!(resync_offset(&mut file, 0, end).unwrap(), 0);

            // With neither an escape nor a line feed to find, the window opens
            // where it was going to.
            let plain = root.join("plain.ansi");
            fs::write(&plain, "x".repeat(64)).unwrap();
            let mut file = File::open(&plain).unwrap();
            assert_eq!(resync_offset(&mut file, 8, 64).unwrap(), 8);

            fs::remove_dir_all(&root).ok();
        }

        /// A pane that narrows must not take the history with it.
        ///
        /// A session is drawn at whatever size the last client attached at, so
        /// a person who shrinks the agent pane used to lose every earlier page
        /// of a Claude Code session outright: it lays out each word at an
        /// absolute column, and a narrower replay clamps every column past the
        /// edge onto the last cell, so the words there overwrite each other.
        /// Not reflowed - destroyed.
        #[test]
        fn history_written_wider_than_the_pane_is_still_read_back_whole() {
            let root = std::env::temp_dir().join(format!(
                "muxloom-width-{}-{}",
                std::process::id(),
                now_ms()
            ));
            fs::create_dir_all(&root).unwrap();
            let path = root.join("wide.ansi");
            let words = [
                "the",
                "dashboard",
                "and",
                "a",
                "person",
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
                "nobody",
                "answered",
                "anything",
            ];
            let mut log = String::new();
            let mut column = 1;
            for word in words {
                log.push_str(&format!("\x1b[{column}G{word}"));
                column += word.len() + 1;
            }
            log.push_str("\r\n");
            assert!(column > 80, "the line has to reach past the narrow pane");
            fs::write(&path, &log).unwrap();

            // Read back on a pane that has since narrowed to 80.
            let read = render_history_file(
                &path,
                80,
                5,
                0,
                5,
                4 * 1024,
                1024 * 1024,
                Anchor::Drawn,
                false,
            )
            .unwrap();
            let text = String::from_utf8_lossy(&read.rows).to_string();
            for word in words {
                assert!(
                    text.contains(word),
                    "{word} was lost from the page: {text:?}"
                );
            }
            // On one row, as it was written: wide enough that the line did
            // not have to be broken, and the page says what width that was so
            // a reader does not cut the rows at the pane's column.
            assert!(
                !read
                    .rows
                    .windows(crate::terminal_session::WRAPPED_ROW_MARK.len())
                    .any(|window| window == crate::terminal_session::WRAPPED_ROW_MARK),
                "the line was rebuilt whole rather than wrapped: {text:?}"
            );
            assert!(
                read.columns > 80,
                "drawn wider than the pane: {}",
                read.columns
            );

            fs::remove_dir_all(&root).ok();
        }

        #[test]
        fn a_history_page_widens_its_window_until_it_reaches_the_rows_asked_for() {
            // A log of full-screen redraws: every frame repaints the same two
            // rows, so a window of it holds far fewer rows of history than its
            // size suggests. The render has to keep reading back until the row
            // that was asked for is inside the window.
            let path = test_state("render-history").paths.history.join("log.ansi");
            let mut log = String::new();
            for line in 1..=400 {
                log.push_str(&format!("\x1b[1;1H\x1b[Kline{line}"));
                for row in 2..=5 {
                    log.push_str(&format!("\x1b[{row};1H\x1b[Kpaint{row}"));
                }
                log.push_str("\x1b[5;1H\r\n");
            }
            fs::write(&path, &log).unwrap();
            // Small enough that reaching 300 rows back takes several widenings.
            let window = (log.len() / 8) as u64;

            let read = render_history_file(
                &path,
                20,
                5,
                300,
                40,
                window,
                log.len() as u64,
                Anchor::Grid,
                false,
            )
            .unwrap();
            let page = String::from_utf8_lossy(&read.rows).into_owned();

            assert_eq!(read.offset_from_bottom, 300, "the row that was asked for");
            assert!(read.total_lines > 300, "rows in all: {}", read.total_lines);
            assert!(page.contains("line9"), "rows from back then: {page:?}");
            assert!(
                !page.contains("line400"),
                "and not the newest ones: {page:?}"
            );

            // A window that may not widen answers with what it could reach.
            let shallow =
                render_history_file(&path, 20, 5, 300, 40, window, window, Anchor::Grid, false)
                    .unwrap();
            assert!(
                shallow.offset_from_bottom < 300,
                "as far back as one window reaches: {}",
                shallow.offset_from_bottom
            );
            assert!(
                !shallow.reached_start,
                "and says it never got to the top of the log"
            );
        }

        /// Two hundred rows that scrolled, and then a long stretch of a
        /// program repainting its screen in place - `alternate` says whether
        /// it took the alternate screen to do it.
        fn painted_in_place(name: &str, alternate: bool) -> PathBuf {
            let path = test_state(name).paths.history.join("log.ansi");
            let mut log: String = (1..=200)
                .map(|line| format!("scrolled{line}\r\n"))
                .collect();
            if alternate {
                log.push_str("\x1b[?1049h");
            }
            for frame in 1..=8_000 {
                log.push_str(&format!("\x1b[1;1H\x1b[Kpaint{frame}"));
            }
            fs::write(&path, &log).unwrap();
            path
        }

        #[test]
        fn a_history_page_stops_widening_once_widening_stops_finding_rows() {
            // The paired case to the test above, where every frame ends in a
            // newline so widening keeps turning up rows. A program painting in
            // place writes without one: the cursor is put back and the row
            // overwritten, so a window inside that finds a screenful however
            // far back it reaches. A read of the screen - every agent sitting
            // in a wait makes one a second - used to widen through that all
            // the way to its ceiling before answering with the screenful it
            // already had on its first look.
            let path = painted_in_place("render-history-still", false);

            // The seed reaches 12,800 bytes and quadruples from there, so the
            // first two looks both land inside the repaint; the third would
            // span the whole log and reach the rows at the top of it.
            let read = render_history_file(
                &path,
                20,
                5,
                0,
                40,
                4 * 1024,
                1024 * 1024,
                Anchor::Drawn,
                false,
            )
            .unwrap();

            assert!(
                !read.reached_start,
                "the read ran to the top of the log to find rows it had already found"
            );
            assert!(
                read.total_lines < 40,
                "and a screenful is all there was: {}",
                read.total_lines
            );
            let page = String::from_utf8_lossy(&read.rows).into_owned();
            assert!(page.contains("paint8000"), "the newest paint: {page:?}");

            // On the alternate screen nothing can ever scroll off, so a page of
            // history stops there as well: no reach back finds more rows.
            let path = painted_in_place("render-history-still-alternate", true);
            let read = render_history_file(
                &path,
                20,
                5,
                0,
                40,
                4 * 1024,
                1024 * 1024,
                Anchor::Grid,
                true,
            )
            .unwrap();
            assert!(!read.reached_start);
        }

        #[test]
        fn a_page_of_history_reaches_back_past_a_screen_painted_in_place() {
            // The dashboard pages back through a session with these reads. A
            // primary-screen program that sat repainting its status in place -
            // Claude Code thinking for ten minutes - writes megabytes that add
            // no rows, and the rows it scrolled before that are still there to
            // be read. Stopping inside the repaint answered with a screenful
            // and said there was more: the next page rounds back to the same
            // offset, gets the same screenful, and the pane said loading
            // forever.
            let path = painted_in_place("render-history-reach-back", false);

            let read = render_history_file(
                &path,
                20,
                5,
                0,
                40,
                4 * 1024,
                1024 * 1024,
                Anchor::Grid,
                false,
            )
            .unwrap();

            assert!(
                read.total_lines >= 40,
                "the page holds the rows it was asked for: {}",
                read.total_lines
            );
            let page = String::from_utf8_lossy(&read.rows).into_owned();
            assert!(
                page.contains("scrolled196"),
                "reached back to what scrolled before the repaint: {page:?}"
            );
        }

        #[test]
        fn a_history_page_keeps_reading_back_while_it_has_reconstructed_nothing() {
            // What Claude Code's log looks like once it has settled: the screen
            // painted once, and then hours of a spinner walking the cursor up,
            // redrawing the one cell that turns, and walking back down. None of
            // that repaints the screen and none of it scrolls, so a window
            // opening inside it replays cursor moves over a blank grid and
            // renders a screenful of blanks -- which the read took for the
            // screen and answered with, leaving every agent asking after that
            // session an empty picture of a window somebody was reading.
            let path = test_state("render-history-barren")
                .paths
                .history
                .join("log.ansi");
            let mut log = String::new();
            for row in 1..=5 {
                log.push_str(&format!("\x1b[{row};1H\x1b[Kpainted{row}"));
            }
            // Walk from the home row down to the one above the last, which
            // draws nothing and scrolls nothing, until the walking alone is
            // several times the window the read starts with.
            for _ in 0..2_400 {
                log.push_str("\x1b[H\r\n\r\n\r\n");
            }
            fs::write(&path, &log).unwrap();
            assert!(
                log.len() > 4 * 4 * 1024,
                "the walking has to outlast two widenings: {}",
                log.len()
            );

            // Asked for a screenful, which is what reading a session's screen
            // asks for -- and what a screenful of blanks answers, so this is
            // the page the old read stopped on. Asking for more than the screen
            // holds happened to escape it: the blanks could not fill a page
            // deeper than they were.
            let read = render_history_file(
                &path,
                20,
                5,
                0,
                5,
                4 * 1024,
                1024 * 1024,
                Anchor::Grid,
                false,
            )
            .unwrap();

            let page = String::from_utf8_lossy(&read.rows).into_owned();
            assert!(
                page.contains("painted1") && page.contains("painted5"),
                "the screen the session is showing: {page:?}"
            );
            assert!(
                read.reached_start,
                "which is only reachable from the top of the log"
            );
        }

        #[test]
        fn a_history_page_that_read_the_whole_log_says_so() {
            // Without this a client has no boundary to stop a scroll at: the
            // size a rendered page reports measures the window it replayed, so
            // one that reached the row asked for always reads as "there may be
            // more above" -- and the view scrolls off the top of the session.
            let path = test_state("render-history-top")
                .paths
                .history
                .join("log.ansi");
            let log: String = (1..=30).map(|line| format!("line{line}\r\n")).collect();
            fs::write(&path, &log).unwrap();

            let read = render_history_file(
                &path,
                20,
                5,
                0,
                500,
                16 * 1024,
                64 * 1024,
                Anchor::Grid,
                false,
            )
            .unwrap();
            assert!(read.reached_start, "a 30-row log is read whole");
            assert_eq!(read.offset_from_bottom, 0);
            // The rows above the screen are the ones a client may scroll to.
            assert!(read.total_lines >= 30, "rows in all: {}", read.total_lines);

            // Asking past the oldest row answers with the oldest row there is.
            let read = render_history_file(
                &path,
                20,
                5,
                5_000,
                500,
                16 * 1024,
                64 * 1024,
                Anchor::Grid,
                false,
            )
            .unwrap();
            assert!(read.reached_start);
            assert_eq!(read.offset_from_bottom, read.total_lines - 5);
        }

        #[test]
        fn a_history_read_that_asks_for_no_lines_does_not_touch_the_log() {
            // A raw read finds the line it was asked for by counting newlines
            // from the top of the log, so asking for one line of a session that
            // paints its screen -- whose few newlines are all at the end -- reads
            // the whole session. The backup asks every session on the machine how
            // long its log is once every five minutes, and asked for one line to
            // find out: every byte of every log lifted off the disk, per pass,
            // for a number the daemon already holds.
            let state = test_state("history-count-only");
            let path = state.paths.history.join("log.ansi");
            let log: String = (1..=5).map(|line| format!("line{line}\r\n")).collect();
            fs::write(&path, &log).unwrap();

            let counted = read_history_file(&path, 5, 5, 0, 0).unwrap();
            assert!(counted.rows.is_empty(), "no lines were asked for");
            assert_eq!(counted.total_lines, 5, "and the count came back anyway");

            // Nothing opens the log, so it does not have to be there: this stops
            // holding the moment the read walks a file again.
            let absent = state.paths.history.join("never-written.ansi");
            let counted = read_history_file(&absent, 5_000_000, 24, 0, 0).unwrap();
            assert_eq!(counted.total_lines, 5_000_000, "the count it was handed");

            // A read that does ask for a line still gets the newest one.
            let page = read_history_file(&path, 5, 5, 0, 1).unwrap();
            assert_eq!(String::from_utf8_lossy(&page.rows), "line5\r\n");
        }

        #[test]
        fn an_overgrown_capture_is_cut_back_to_a_line_and_only_where_no_keeper_writes() {
            // Nothing ever took output out of a capture, so one grew until the
            // disk was full: four point nine gigabytes across this machine's
            // sessions, six hundred megabytes in the largest of them.
            let state = test_state("capture-trim");
            let path = state.paths.history.join("muxloomd-claude-1-2-3.ansi");
            // The oldest half is what goes; the newest is what a reader wants.
            let old: String = (1..=400).map(|line| format!("old{line}\r\n")).collect();
            let new: String = (1..=400).map(|line| format!("new{line}\r\n")).collect();
            fs::write(&path, format!("{old}{new}")).unwrap();
            let whole = fs::metadata(&path).unwrap().len();

            let dropped = trim_capture(&path, new.len() as u64).unwrap();
            let kept = fs::read_to_string(&path).unwrap();
            assert_eq!(dropped, whole - kept.len() as u64);
            assert!(kept.ends_with("new400\r\n"), "the newest output stays");
            assert!(!kept.contains("old1\r\n"), "the oldest goes");
            // Cut on a line, never inside one: a replay that starts halfway
            // through an escape sequence paints the rest of it as text.
            assert!(kept.starts_with("new"), "{}", &kept[..12.min(kept.len())]);
            // Nothing is left lying beside it.
            assert!(
                !state
                    .paths
                    .history
                    .join("muxloomd-claude-1-2-3.ansi.trimming")
                    .exists()
            );
            // A capture already inside the ceiling is left exactly as it is.
            assert_eq!(trim_capture(&path, whole).unwrap(), 0);
            assert_eq!(fs::read_to_string(&path).unwrap(), kept);

            // A capture whose keeper socket is on disk belongs to a session
            // still writing to it. The keeper is the one process here that is
            // never updated, so it cannot be told its file was replaced: cut
            // that one and its output goes to an inode with no name.
            let held = state.paths.history.join("muxloomd-claude-4-5-6.ansi");
            fs::write(&held, format!("{old}{new}")).unwrap();
            fs::create_dir_all(&state.paths.keepers).unwrap();
            fs::write(
                keeper::socket_path_for(&state.paths.keepers, "muxloomd-claude-4-5-6"),
                "",
            )
            .unwrap();
            let before = fs::read(&held).unwrap();
            trim_stopped_captures(&state.paths);
            assert_eq!(fs::read(&held).unwrap(), before, "a keeper owns this one");
        }

        #[test]
        fn a_page_near_the_end_of_a_log_is_read_from_the_end() {
            // Finding a line by its number means counting newlines, and counted
            // from the top that costs every byte before the page. The page
            // nearly every read asks for is the newest one, so the read that
            // was cheapest to write was the one that walked the whole session
            // to hand back its last few rows -- six hundred megabytes of log,
            // on this machine, for a screen of history.
            let state = test_state("history-from-the-end");
            let path = state.paths.history.join("log.ansi");
            let line = |number: usize| format!("line{number}\r\n");
            let log: String = (1..=200).map(line).collect();
            fs::write(&path, &log).unwrap();

            // The page begins where the page is, rather than at byte zero.
            let mut file = File::open(&path).unwrap();
            let before: String = (1..=199).map(line).collect();
            assert_eq!(
                line_start_from_the_end(&mut file, 200, 199).unwrap(),
                Some(before.len() as u64),
                "the last line begins after the ones before it"
            );
            // Except for the one page that really does begin there.
            assert_eq!(line_start_from_the_end(&mut file, 200, 0).unwrap(), None);
            // And a count reaching past what is on the disk falls back to it,
            // rather than to a byte offset the file does not hold.
            assert_eq!(line_start_from_the_end(&mut file, 500, 300).unwrap(), None);

            // The rows themselves do not change: every offset a client can
            // scroll to reads what walking from the top would have given. Both
            // directions are in here -- the near end for the newest pages, the
            // top for the oldest -- and they have to agree.
            for offset in 0..=176 {
                let page = read_history_file(&path, 200, 24, offset, 3).unwrap();
                let end = 200 - offset;
                let expected: String = ((end - 2)..=end).map(line).collect();
                assert_eq!(
                    String::from_utf8_lossy(&page.rows),
                    expected,
                    "the page {offset} rows up from the bottom"
                );
            }
        }

        #[test]
        fn a_search_reads_a_line_longer_than_a_screen_in_stretches() {
            // A capture is not made of lines. An agent that paints its screen
            // puts the cursor back where it wants it rather than ending a line,
            // so a whole session arrives as one line -- four hundred megabytes
            // of it on this machine, holding two newlines. The search read a
            // line whole before looking at it: one allocation the size of the
            // session, and two more that size again to case fold it.
            let state = test_state("search-long-line");
            let path = state.paths.history.join("paint.ansi");
            let mut log = String::from("first line of the log\r\n");
            while log.len() < SEARCH_LINE_CHUNK * 3 {
                log.push_str("\x1b[1;1H\x1b[Kpaint");
            }
            log.push_str("the needle we are after");
            fs::write(&path, &log).unwrap();

            // Finding it at all means the scan carried on past the first
            // stretch, and found it once rather than once per stretch.
            let found = search_history_file(&path, "needle we are after", 12).unwrap();
            assert_eq!(found.len(), 1, "the line that held it: {found:?}");
            assert_eq!(found[0].line_number, 2, "the line after the first");

            // And no stretch of that line was ever held whole.
            let mut reader = BufReader::new(File::open(&path).unwrap());
            let mut buffer = Vec::new();
            let ended = read_line_stretch(&mut reader, &mut buffer, SEARCH_LINE_CHUNK).unwrap();
            assert_eq!(ended, Some(true), "the first line ends where it ends");
            assert_eq!(buffer, b"first line of the log\r\n");
            let ended = read_line_stretch(&mut reader, &mut buffer, SEARCH_LINE_CHUNK).unwrap();
            assert_eq!(ended, Some(false), "and the one after it runs on");
            assert_eq!(
                buffer.len(),
                SEARCH_LINE_CHUNK,
                "a stretch of the line, not the line"
            );

            // A word lying across the seam between two stretches is in neither
            // of them, so the tail of one is searched again with the next.
            let seam = state.paths.history.join("seam.ansi");
            let needle = "straddling-the-seam";
            let mut log = String::new();
            while log.len() < SEARCH_LINE_CHUNK - 5 {
                log.push('x');
            }
            log.push_str(needle);
            fs::write(&seam, &log).unwrap();
            let found = search_history_file(&seam, needle, 12).unwrap();
            assert_eq!(found.len(), 1, "a word split across the seam: {found:?}");
        }

        #[test]
        fn a_waiting_accept_loop_takes_a_connection_as_it_lands() {
            let state = test_state("accept-wait");
            let listener = UnixListener::bind(&state.paths.socket).unwrap();
            listener.set_nonblocking(true).unwrap();

            // With nothing connecting, the wait is its own timeout: this is the
            // loop looking up to see whether it still serves the directory.
            let started = Instant::now();
            wait_for_connection(&listener, Duration::from_millis(150)).unwrap();
            assert!(
                started.elapsed() >= Duration::from_millis(100),
                "waited {:?}",
                started.elapsed()
            );
            assert!(listener.accept().is_err(), "and nothing had connected");

            // A client already in the backlog is handed over at once. Sleeping
            // the interval instead -- which is what the loop used to do, and
            // what any wait that does not watch the socket does -- would sit on
            // this connection for the whole five seconds.
            let client = UnixStream::connect(&state.paths.socket).unwrap();
            let started = Instant::now();
            wait_for_connection(&listener, Duration::from_secs(5)).unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "a queued connection waited {:?}",
                started.elapsed()
            );
            assert!(
                listener.accept().is_ok(),
                "and it is the one that connected"
            );
            drop(client);
        }

        #[test]
        fn a_page_reads_back_as_far_as_the_page_is_deep() {
            // A wait polls eighty rows once a round, a screen read asks for two
            // hundred, and an attach seeds five thousand. One window served all
            // three, so the two shallow ones seeked back and replayed the
            // attach's sixteen megabytes through a fresh emulator -- every
            // round, for every waiting agent -- to answer with a screen the
            // daemon was already holding.
            const COLUMNS: u16 = 200;
            let window = |rows| {
                seed_window(
                    rows,
                    COLUMNS,
                    SCROLLBACK_SEED_BYTES_MIN,
                    SCROLLBACK_SEED_BYTES_MAX,
                )
            };

            assert!(
                window(80) * 32 < window(5_000),
                "a poll reads a fraction of what a seed does: {} against {}",
                window(80),
                window(5_000)
            );
            assert!(
                window(5_000) > 8 * 1024 * 1024,
                "and the deepest page still reads back about what it always \
                 did: {}",
                window(5_000)
            );
            // Deeper pages reach further back, between the two bounds.
            assert!(window(200) > window(80) && window(2_000) > window(200));
            assert_eq!(
                window(1),
                SCROLLBACK_SEED_BYTES_MIN,
                "one row still reads a window worth opening the file for"
            );
            assert_eq!(
                seed_window(
                    usize::MAX,
                    u16::MAX,
                    SCROLLBACK_SEED_BYTES_MIN,
                    SCROLLBACK_SEED_BYTES_MAX
                ),
                SCROLLBACK_SEED_BYTES_MAX,
                "and no page reads past the ceiling"
            );
            // A caller whose ceiling is under the floor is held to the ceiling,
            // which is what the widening test asks for when it forbids widening.
            assert_eq!(seed_window(1, 1, 4_096, 512), 512);
        }

        #[test]
        fn resolve_executable_prefers_path_over_a_cwd_named_entry() {
            // Simulate `~/Works`, which contains a `claude` *directory* that
            // portable-pty would otherwise exec (and abort on) instead of the
            // real CLI. Resolving against PATH must ignore the cwd entirely.
            let root = test_state("resolve-exe").paths.root.clone();
            let bin = root.join("bin");
            let cwd = root.join("cwd");
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(cwd.join("claude")).unwrap(); // a `claude` directory in cwd
            let real = bin.join("claude");
            fs::write(&real, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();

            let path_env = std::ffi::OsString::from(bin.to_str().unwrap());
            let resolved = resolve_executable_on_path("claude", Some(path_env.as_os_str()));
            assert_eq!(resolved, Some(real.into_os_string()));
        }

        #[test]
        fn resolve_executable_honours_explicit_paths_and_refuses_unresolved_names() {
            // An explicit path is honoured verbatim.
            assert_eq!(
                resolve_executable_on_path("/usr/bin/env", None),
                Some(std::ffi::OsString::from("/usr/bin/env"))
            );
            // A non-executable match on PATH is skipped; with nothing else to
            // find, resolution returns None so the caller refuses to launch
            // instead of falling back to a binary in the working directory.
            let root = test_state("resolve-missing").paths.root.clone();
            fs::write(root.join("claude"), b"data").unwrap(); // exists but not +x
            let path_env = std::ffi::OsString::from(root.to_str().unwrap());
            assert_eq!(
                resolve_executable_on_path("claude", Some(path_env.as_os_str())),
                None
            );
            // A bare name with no PATH to search is likewise refused.
            assert_eq!(resolve_executable_on_path("claude", None), None);
        }

        #[test]
        fn a_listing_classifies_a_symlink_by_what_it_points_at() {
            let root = std::env::temp_dir().join(format!(
                "muxloomd-symlinks-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::create_dir_all(root.join("releases")).unwrap();
            fs::write(root.join("notes.txt"), b"hello").unwrap();
            std::os::unix::fs::symlink(root.join("releases"), root.join("current")).unwrap();
            std::os::unix::fs::symlink(root.join("notes.txt"), root.join("latest.txt")).unwrap();
            std::os::unix::fs::symlink(root.join("gone"), root.join("broken")).unwrap();

            let listing = native_list_files(root.to_str().unwrap()).unwrap();
            let entry = |name: &str| {
                listing
                    .entries
                    .iter()
                    .find(|entry| entry.name == name)
                    .unwrap_or_else(|| panic!("{name} missing from listing"))
                    .clone()
            };

            // A link to a directory has to open like a directory, or a deploy
            // tree laid out as current -> releases/vN is a dead end.
            let current = entry("current");
            assert_eq!(current.kind, FileEntryKind::Directory);
            assert!(current.symlink);
            // A link to a file previews, and reports the target's size.
            let latest = entry("latest.txt");
            assert_eq!(latest.kind, FileEntryKind::File);
            assert!(latest.symlink);
            assert_eq!(latest.size, 5);
            // A link that resolves to nothing stays unopenable.
            let broken = entry("broken");
            assert_eq!(broken.kind, FileEntryKind::Other);
            assert!(broken.symlink);
            // Plain entries are unchanged and never flagged as links.
            assert_eq!(entry("releases").kind, FileEntryKind::Directory);
            assert!(!entry("releases").symlink);
            assert!(!entry("notes.txt").symlink);

            fs::remove_dir_all(&root).ok();
        }

        #[test]
        fn a_daemon_keeps_a_copy_of_itself_that_outlives_its_install() {
            let root = std::env::temp_dir().join(format!(
                "muxloomd-stash-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let paths = DaemonPaths::under(root.clone());
            paths.prepare().unwrap();
            let install = root.join("installed-muxloomd");
            fs::write(&install, b"#!/bin/sh\nexit 7\n").unwrap();
            fs::set_permissions(&install, fs::Permissions::from_mode(0o755)).unwrap();
            // Something an older generation left behind.
            let stale = paths.bin.join("muxloomd-older-1-1");
            fs::write(&stale, b"old").unwrap();

            let stashed = stash_executable(&paths, &install).unwrap();
            assert!(stashed.starts_with(&paths.bin));
            assert_eq!(fs::read(&stashed).unwrap(), fs::read(&install).unwrap());
            assert_ne!(
                fs::metadata(&stashed).unwrap().permissions().mode() & 0o100,
                0
            );
            // Only ever one copy: the previous generation's is not this
            // daemon's build, and nothing is going to start a keeper from it.
            assert!(!stale.exists());

            // Asking again for the same binary settles on the same copy
            // rather than writing it out a second time.
            assert_eq!(stash_executable(&paths, &install).unwrap(), stashed);

            // The whole point: the install goes away — an upgrade, an
            // uninstall — and a keeper can still be started.
            fs::remove_file(&install).unwrap();
            assert!(stashed.exists());
            assert_eq!(
                Command::new(&stashed).status().unwrap().code(),
                Some(7),
                "the copy has to still run"
            );

            fs::remove_dir_all(&root).ok();
        }

        fn test_state(name: &str) -> Arc<DaemonState> {
            // A short, fixed prefix: the state dir carries keeper sockets, and
            // a socket path must stay under the ~104-byte sockaddr_un limit —
            // macOS's per-user temp dir alone nearly exhausts it.
            let root = PathBuf::from("/tmp").join(format!(
                "mxl-{name}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos()
            ));
            let paths = DaemonPaths::under(root);
            paths.prepare().unwrap();
            Arc::new(DaemonState::new(paths, KeeperMode::InProcess))
        }

        /// Take the state directory away once the daemon has finished writing
        /// to it.
        ///
        /// Serving the last request is not the daemon going quiet. A stop is
        /// asynchronous on purpose — the kill goes to the keeper and the death
        /// lands later, on the session's own reader thread, which marks the
        /// record dead and writes it out one more time — and the transcript
        /// scan persists on its own schedule besides. So joining the thread
        /// that served the client says nothing about the two threads still
        /// holding a pen.
        ///
        /// What that costs a removal is not a permissions error or a missing
        /// file, either of which would name itself. `persist_session_metadata`
        /// publishes by writing a uniquely named temporary beside the record
        /// and renaming it, so a write landing mid-walk puts a *new* entry in a
        /// directory the removal has already emptied, and the failure surfaces
        /// three levels up as `ENOTEMPTY` on the root — the one error message
        /// that says nothing about which file or why. Retrying is the whole
        /// answer: those writers are finishing, not starting, and a loaded CI
        /// runner is only the machine slow enough to let one of them be caught
        /// at it.
        fn discard_root(root: PathBuf) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match fs::remove_dir_all(&root) {
                    Ok(()) => return,
                    Err(error) if Instant::now() >= deadline => {
                        panic!("could not remove {}: {error}", root.display())
                    }
                    Err(_) => thread::sleep(Duration::from_millis(25)),
                }
            }
        }

        fn armed_trigger(
            matched: bool,
            cooldown_ms: u64,
            last_fired_at: Option<u64>,
        ) -> ArmedTrigger {
            ArmedTrigger {
                spec: Trigger {
                    id: "trg-1".into(),
                    session_id: "session-1".into(),
                    pattern: "Ready".into(),
                    action: TriggerAction::Notify {
                        text: "it said ready".into(),
                    },
                    once: false,
                    cooldown_ms,
                    created_at: 100,
                    last_fired_at,
                    fires: 0,
                },
                matched,
            }
        }

        #[test]
        fn a_trigger_fires_on_arrival_and_not_while_its_pattern_sits_there() {
            // The pattern arrives.
            assert!(trigger_fires(&armed_trigger(false, 0, None), true, 1_000));
            // It is still there on the next frame, and on every frame after.
            assert!(!trigger_fires(&armed_trigger(true, 0, None), true, 1_000));
            // It goes away without firing anything.
            assert!(!trigger_fires(&armed_trigger(true, 0, None), false, 1_000));
            // A pattern that flickers back inside the cooldown is one event.
            assert!(!trigger_fires(
                &armed_trigger(false, 5_000, Some(1_000)),
                true,
                3_000
            ));
            // Past the cooldown it is a new one.
            assert!(trigger_fires(
                &armed_trigger(false, 5_000, Some(1_000)),
                true,
                6_000
            ));
        }

        /// A raw page is found by line number and bounded by how many lines
        /// the log is said to hold, and a daemon only ever counted the lines
        /// it recorded itself. Both of the ways a session outlives a daemon -
        /// revived onto the log it left behind, adopted mid-conversation by
        /// the next generation - hand it a log it counted none of. Reported
        /// short, the scrollback stops dead a screen below where the daemon
        /// came in, with the whole conversation before that sitting in the
        /// file, unreachable.
        #[test]
        fn a_log_this_daemon_did_not_write_still_counts_towards_the_scrollback() {
            let state = test_state("inherited-lines");
            let root = state.paths.root.clone();
            let id = "muxloomd-terminal-inherited-lines";
            let start = |created_at: u64| {
                launch_session(
                    &state,
                    id.into(),
                    "terminal".into(),
                    "/tmp".into(),
                    String::new(),
                    false,
                    "/bin/cat".into(),
                    vec![],
                    vec![],
                    created_at,
                    80,
                    24,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };

            let first = start(1);
            let history = first.history_path.clone();
            first.archive().unwrap();
            drop(first);

            // A conversation longer than the tail any replay carries, so that
            // most of it is log the reviving daemon never sees a byte of.
            let mut log = Vec::new();
            let mut lines = 0usize;
            while log.len() < RECENT_OUTPUT_LIMIT + 512 * 1024 {
                log.extend_from_slice(format!("line {lines}\r\n").as_bytes());
                lines += 1;
            }
            fs::write(&history, &log).unwrap();

            let revived = start(1);
            assert_eq!(
                revived
                    .read_history(0, 1, false, Anchor::Grid)
                    .unwrap()
                    .total_lines,
                lines,
                "the log it came back to is part of how long the log is"
            );
            // And the number is not just reported: it is what the paging is
            // measured against, so a page from before the revival is asked
            // for by an offset the old count would have clamped away.
            let deep = revived
                .read_history(lines - 100, 1, false, Anchor::Grid)
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&deep.rows).trim_end(),
                "line 99",
                "a page from before the revival is still reachable"
            );

            revived.archive().unwrap();
            discard_root(root);
        }

        #[test]
        fn an_archived_session_revives_on_its_own_id_and_keeps_its_record() {
            let state = test_state("revive-id");
            let id = "muxloomd-terminal-revive-id";
            let first = launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                111,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            first.write_input(b"marker line\r").unwrap();
            let history = state.paths.history.join(format!("{id}.ansi"));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !fs::read(&history)
                .unwrap_or_default()
                .windows(11)
                .any(|w| w == b"marker line")
            {
                assert!(Instant::now() < deadline, "the history never saw the input");
                thread::sleep(Duration::from_millis(20));
            }
            first.archive().unwrap();
            drop(first);

            // The same number arriving again is that conversation coming back,
            // not a second identity for it: the record revives in place.
            let revived = launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                999,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let snapshot = revived.snapshot();
            assert_eq!(snapshot.id, id);
            assert_eq!(snapshot.label, "coordinator");
            assert_eq!(snapshot.created_at, 111);
            assert!(!snapshot.archived);
            // The archived record is gone from the archive and there is
            // exactly one holder of the number again.
            assert!(
                !state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains_key(id)
            );
            assert_eq!(
                state
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .values()
                    .filter(|session| session.snapshot().id == id)
                    .count(),
                1
            );
            // And its history was appended to, not replaced.
            assert!(
                fs::read(&history)
                    .unwrap()
                    .windows(11)
                    .any(|w| w == b"marker line")
            );
        }

        /// A revival reopens the conversation it is given, keeps the limits
        /// the record held, and is no longer anybody's past; a resume onto a
        /// new number takes the archived record's limits with its label.
        #[test]
        fn a_revival_takes_the_conversation_it_is_given_and_a_resume_keeps_the_limits() {
            let state = test_state("revive-seed");
            let root = state.paths.root.clone();
            let launch = |id: &str, conversation: &str, powers| {
                launch_session(
                    &state,
                    id.into(),
                    "claude".into(),
                    "/tmp".into(),
                    "helper".into(),
                    false,
                    "/bin/sh".into(),
                    vec![
                        "-c".into(),
                        "cat".into(),
                        "--resume".into(),
                        conversation.into(),
                    ],
                    vec![],
                    111,
                    80,
                    24,
                    Some("muxloomd-claude-lead".into()),
                    powers,
                    None,
                    None,
                )
                .unwrap()
            };
            let limited = crate::model::Powers {
                reach: crate::model::Reach::Parent,
                launches: Vec::new(),
                may_reach_person: false,
            };
            let first = launch(
                "muxloomd-claude-revive-seed",
                "conv-a",
                Some(limited.clone()),
            );
            assert_eq!(first.snapshot().thread.as_deref(), Some("conv-a"));
            first.archive().unwrap();
            drop(first);

            // Back on its own number, onto another conversation: that one,
            // not the one the record was on.
            let revived = launch("muxloomd-claude-revive-seed", "conv-b", None);
            let snapshot = revived.snapshot();
            assert_eq!(snapshot.thread.as_deref(), Some("conv-b"));
            assert_eq!(snapshot.powers.as_ref(), Some(&limited));
            assert!(snapshot.resumed_to.is_none());
            revived.archive().unwrap();
            drop(revived);

            // Reopened on a new number: the label, the parent and the limits
            // of the record it came from all come with it.
            let moved = launch("muxloomd-claude-revive-moved", "conv-b", None);
            let snapshot = moved.snapshot();
            assert_eq!(
                snapshot.resumed_from.as_deref(),
                Some("muxloomd-claude-revive-seed")
            );
            assert_eq!(snapshot.powers.as_ref(), Some(&limited));
            moved.archive().unwrap();
            drop(moved);
            discard_root(root);
        }

        #[test]
        fn a_revival_that_cannot_start_leaves_the_archive_where_it_found_it() {
            let state = test_state("revive-refused");
            let id = "muxloomd-terminal-revive-refused";
            let first = launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                111,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            first.archive().unwrap();
            drop(first);
            // Whether the conversation is still there to come back as itself,
            // asked of both indexes because an archive that has not been
            // reloaded since still sits among the live records - and asked
            // about who it was, not just that something answers to the
            // number.
            let still_archived = || {
                let live = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(id)
                    .map(|session| session.snapshot());
                let record = match live {
                    Some(record) => Some(record),
                    None => state
                        .persisted_sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(id)
                        .map(|entry| entry.snapshot()),
                };
                record.is_some_and(|record| {
                    record.archived && record.label == "coordinator" && record.created_at == 111
                })
            };
            assert!(still_archived(), "the fixture never reached the archive");

            // The two ways a revival of a real record is refused by something
            // outside the record: the folder that conversation ran in is gone,
            // and the CLI it ran is no longer installed. Both are ordinary on
            // a machine a few months on from the conversation.
            let missing = state.paths.scratch.join("a-folder-that-was-removed");
            let refused = |path: String, executable: String| {
                let outcome = launch_session(
                    &state,
                    id.into(),
                    "terminal".into(),
                    path,
                    String::new(),
                    false,
                    executable,
                    vec![],
                    vec![],
                    999,
                    80,
                    24,
                    None,
                    None,
                    None,
                    None,
                );
                assert!(
                    outcome.is_err(),
                    "a revival that cannot start must not report success"
                );
            };
            refused(missing.to_string_lossy().into_owned(), "/bin/cat".into());
            assert!(
                still_archived(),
                "a revival refused for its folder took the record with it"
            );
            refused("/tmp".into(), "muxloom-no-such-binary-anywhere".into());
            assert!(
                still_archived(),
                "a revival refused for its executable took the record with it"
            );

            // Which is the whole point: the conversation is still there to
            // come back as itself once the reason it could not start is dealt
            // with. A record that had been dropped would come back here as a
            // nameless session created just now.
            let revived = launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                999,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let snapshot = revived.snapshot();
            assert_eq!(snapshot.label, "coordinator");
            assert_eq!(snapshot.created_at, 111);
            assert!(!still_archived());
        }

        /// A revival whose keeper never comes up is a failed launch, not a
        /// live session, and its record has to keep saying what the daemon
        /// knows. The in-place launch writes fresh live metadata before it
        /// tries the keeper; when the keeper refuses to start, that write has
        /// to be undone even though the ended session is still in the live
        /// index, where the rollback's index check once mistook it for a
        /// launch that had already replaced the record.
        ///
        /// Left claiming to be live, the record is read by the next daemon as
        /// an interrupted session: it is recovered into the archive with a
        /// false "muxloomd stopped unexpectedly" note in the transcript of a
        /// session whose revival the user was just told had failed.
        #[test]
        fn a_revival_whose_keeper_will_not_start_leaves_its_record_where_it_was() {
            let state = test_state("revive-keeper-fail");
            let root = state.paths.root.clone();
            let id = "muxloomd-terminal-revive-keeper-fail";
            let launch = |created_at: u64| {
                launch_session(
                    &state,
                    id.into(),
                    "terminal".into(),
                    "/tmp".into(),
                    "coordinator".into(),
                    false,
                    "/bin/cat".into(),
                    vec![],
                    vec![],
                    created_at,
                    80,
                    24,
                    None,
                    None,
                    None,
                    None,
                )
            };
            launch(111).unwrap().archive().unwrap();
            let metadata_path = state.paths.sessions.join(format!("{id}.json"));
            let history_path = state.paths.history.join(format!("{id}.ansi"));
            let on_disk = || -> DaemonSession {
                serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap()
            };
            let record = on_disk();
            assert!(record.archived && record.dead && record.archived_at.is_some());
            assert_eq!(record.created_at, 111);

            // A directory where the keeper's socket belongs makes the bind
            // fail, which is the last step of a launch that can fail after its
            // fresh metadata is already on disk.
            let socket = keeper::socket_path_for(&state.paths.keepers, id);
            let _ = fs::remove_file(&socket);
            fs::create_dir_all(&socket).unwrap();
            let outcome = launch(999);
            assert!(
                outcome.is_err(),
                "the keeper cannot bind; the launch cannot be"
            );

            let record = on_disk();
            assert!(
                record.archived,
                "a failed revival left its record claiming the session is not archived"
            );
            assert!(
                record.dead,
                "a failed revival left its record claiming the session is live"
            );
            assert!(
                record.archived_at.is_some(),
                "a failed revival dropped when the session ended"
            );
            assert_eq!(record.created_at, 111, "the record is the same session");
            assert_eq!(record.label, "coordinator");
            // The record was in the live index, and stays there: the failed
            // launch must not file a second copy under the archive.
            assert!(
                !state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains_key(id)
            );

            // What the next daemon start would make of the record. Read the
            // way startup reads it: an unarchived, unended record is an
            // interruption, and gets marked as one in the transcript.
            load_persisted_session(&state.paths, &metadata_path)
                .unwrap()
                .expect("the ended session must still be on disk to read back");
            assert!(
                !String::from_utf8_lossy(&fs::read(&history_path).unwrap_or_default())
                    .contains("muxloomd stopped unexpectedly"),
                "the next daemon start would invent an interruption for a session that ended"
            );

            fs::remove_dir_all(&socket).ok();
            discard_root(root);
        }

        #[test]
        fn a_refused_revival_puts_the_record_back_in_the_index_it_came_out_of() {
            let state = test_state("revive-indexes");
            let refuse = |state: &Arc<DaemonState>, id: &str| {
                let missing = state.paths.scratch.join("a-folder-that-was-removed");
                let outcome = launch_session(
                    state,
                    id.into(),
                    "terminal".into(),
                    missing.to_string_lossy().into_owned(),
                    String::new(),
                    false,
                    "/bin/cat".into(),
                    vec![],
                    vec![],
                    999,
                    80,
                    24,
                    None,
                    None,
                    None,
                    None,
                );
                assert!(outcome.is_err(), "the folder is gone; the launch cannot be");
            };

            // The archive index, which is where every record sits once a
            // daemon has restarted and read it back off disk.
            let filed = "muxloomd-terminal-revive-filed";
            let first = launch_session(
                &state,
                filed.into(),
                "terminal".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                111,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            first.archive().unwrap();
            let record = first.snapshot();
            drop(first);
            // A daemon that has gone leaves records behind and not keepers,
            // so the restart reads this one out of a directory with nothing
            // listening in it - which is the only way a record reaches the
            // archive index rather than being left to adoption.
            let next = test_state("revive-filed");
            persist_session_metadata(&next.paths.sessions.join(format!("{filed}.json")), &record)
                .unwrap();
            fs::write(next.paths.history.join(format!("{filed}.ansi")), b"").unwrap();
            let restarted = Arc::new(DaemonState::new(next.paths.clone(), KeeperMode::InProcess));
            let archived = |state: &DaemonState| {
                state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(filed)
                    .map(|entry| entry.snapshot())
            };
            assert!(
                archived(&restarted).is_some(),
                "the restart never read the record back"
            );
            refuse(&restarted, filed);
            let back = archived(&restarted)
                .expect("the archive lost the record it handed to a launch that failed");
            assert_eq!(back.label, "coordinator");
            // Still *archived*, which is the part that matters: the archive
            // hands a record back only if it reached the archive, so one
            // filed there in any other state is one the number can never
            // revive as again.
            assert!(back.archived);

            // And the running index, where a session this daemon ran itself
            // stays however it ended - a record there has not been filed and
            // must not be.
            let ended = "muxloomd-terminal-revive-ended";
            let worker = launch_session(
                &state,
                ended.into(),
                "terminal".into(),
                "/tmp".into(),
                "worker".into(),
                false,
                "/bin/echo".into(),
                vec![],
                vec![],
                222,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.snapshot().dead {
                assert!(Instant::now() < deadline, "the session never ended");
                thread::sleep(Duration::from_millis(20));
            }
            drop(worker);
            refuse(&state, ended);
            let live = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(ended)
                .map(|session| session.snapshot());
            let live = live.expect("a session that only ended was taken out of the running index");
            assert_eq!(live.label, "worker");
            assert!(
                state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(ended)
                    .is_none(),
                "an ended session was filed under the archive it never reached"
            );

            // Which is the whole point of putting each back where it was:
            // both numbers still revive as the conversations they were.
            for (state, id, label, created) in [
                (&restarted, filed, "coordinator", 111),
                (&state, ended, "worker", 222),
            ] {
                let revived = launch_session(
                    state,
                    id.into(),
                    "terminal".into(),
                    "/tmp".into(),
                    String::new(),
                    false,
                    "/bin/cat".into(),
                    vec![],
                    vec![],
                    999,
                    80,
                    24,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let snapshot = revived.snapshot();
                assert_eq!(snapshot.label, label);
                assert_eq!(snapshot.created_at, created);
            }
        }

        /// A record on disk, put where a restart will read it into the
        /// archive index: a folder with no keeper socket in it, which is the
        /// only way a record gets there rather than being left to adoption.
        fn restarted_around(name: &str, record: &DaemonSession) -> Arc<DaemonState> {
            let next = test_state(name);
            persist_session_metadata(
                &next.paths.sessions.join(format!("{}.json", record.id)),
                record,
            )
            .unwrap();
            fs::write(next.paths.history.join(format!("{}.ansi", record.id)), b"").unwrap();
            Arc::new(DaemonState::new(next.paths.clone(), KeeperMode::InProcess))
        }

        #[test]
        fn a_session_that_only_ended_comes_back_on_its_own_number_after_a_restart() {
            let state = test_state("ended-revives-after-restart");
            let id = "muxloomd-terminal-ended-restart";
            let worker = launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                "worker".into(),
                false,
                "/bin/echo".into(),
                vec![],
                vec![],
                333,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.snapshot().dead {
                assert!(Instant::now() < deadline, "the session never ended");
                thread::sleep(Duration::from_millis(20));
            }
            let record = worker.snapshot();
            drop(worker);
            assert!(
                !record.archived,
                "a session that ended on its own is not a session anyone retired"
            );

            let restarted = restarted_around("ended-restart-read-back", &record);
            let filed = restarted
                .persisted_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(id)
                .map(|entry| entry.snapshot())
                .expect("the restart never read the record back");
            assert!(!filed.archived && filed.dead);

            // The number is the conversation's, and a daemon restarting in
            // between is not an event the conversation took part in.
            let revived = launch_session(
                &restarted,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                999,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .expect("a session that only ended could not come back on its own number");
            let snapshot = revived.snapshot();
            assert_eq!(snapshot.label, "worker");
            assert_eq!(snapshot.created_at, 333);
        }

        #[test]
        fn a_session_the_daemon_never_put_down_is_filed_as_one_it_did() {
            let state = test_state("interrupted-filed");
            let id = "muxloomd-terminal-interrupted";
            let session = launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                "worker".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                111,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // A record caught mid-flight: how this session ended went unwritten
            // because the daemon that would have written it is what stopped.
            let mut record = session.snapshot();
            assert!(!record.dead && !record.archived);
            record.pid = None;

            let restarted = restarted_around("interrupted-read-back", &record);
            let filed = restarted
                .persisted_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(id)
                .map(|entry| entry.snapshot())
                .expect("the restart never read the record back");
            assert!(filed.dead);
            assert!(
                filed.archived,
                "the transcript is told this session was archived; the record has to say the same"
            );
            assert!(
                filed.archived_at.is_some(),
                "nothing says when it stopped, so its folder will order it by when it began"
            );
            drop(session);
        }

        #[test]
        fn a_record_that_already_moved_is_refused_out_of_the_archive_too() {
            let state = test_state("moved-record-refused");
            let previous = "muxloomd-terminal-moved-from";
            let successor = "muxloomd-terminal-moved-to";
            let first = launch_session(
                &state,
                previous.into(),
                "terminal".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                444,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            first.archive().unwrap();
            let mut record = first.snapshot();
            drop(first);
            record.dead = true;
            record.pid = None;
            record.resumed_to = Some(successor.into());

            let restarted = restarted_around("moved-record-read-back", &record);
            let running = launch_session(
                &restarted,
                successor.into(),
                "terminal".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                555,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            // The move is written on the record, and the record outlives the
            // daemon that wrote it: reading it back off the disk must not
            // read the move off it too.
            let error = match launch_session(
                &restarted,
                previous.into(),
                "terminal".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                999,
                80,
                24,
                None,
                None,
                None,
                None,
            ) {
                Ok(_) => panic!("one conversation was started in two places at once"),
                Err(error) => format!("{error:#}"),
            };
            assert!(
                error.contains("already resumed as") && error.contains(successor),
                "the refusal never names where the conversation went: {error}"
            );
            // And the record is still there to be told that again.
            assert!(
                restarted
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains_key(previous),
                "a refused revival took the record with it"
            );
            drop(running);
        }

        #[test]
        fn multi_hop_resumed_successor_blocks_duplicate_revival() {
            let state = test_state("multi-hop-successor");
            let first = "muxloomd-terminal-hop-1";
            let second = "muxloomd-terminal-hop-2";
            let third = "muxloomd-terminal-hop-3";

            let s1 = launch_session(
                &state,
                first.into(),
                "terminal".into(),
                "/tmp".into(),
                "hop".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                100,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            s1.archive().unwrap();
            let mut r1 = s1.snapshot();
            r1.dead = true;
            r1.pid = None;
            r1.resumed_to = Some(second.into());

            let s2 = launch_session(
                &state,
                second.into(),
                "terminal".into(),
                "/tmp".into(),
                "hop".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                200,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            s2.archive().unwrap();
            let mut r2 = s2.snapshot();
            r2.dead = true;
            r2.pid = None;
            r2.resumed_to = Some(third.into());

            let s3 = launch_session(
                &state,
                third.into(),
                "terminal".into(),
                "/tmp".into(),
                "hop".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                300,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            // Persist r1 and r2 as archived records pointing A -> B -> C (live).
            let next = test_state("multi-hop-successor-check");
            persist_session_metadata(&next.paths.sessions.join(format!("{first}.json")), &r1)
                .unwrap();
            fs::write(next.paths.history.join(format!("{first}.ansi")), b"").unwrap();
            persist_session_metadata(&next.paths.sessions.join(format!("{second}.json")), &r2)
                .unwrap();
            fs::write(next.paths.history.join(format!("{second}.ansi")), b"").unwrap();
            let restarted = Arc::new(DaemonState::new(next.paths.clone(), KeeperMode::InProcess));
            restarted
                .sessions
                .lock()
                .unwrap()
                .insert(third.into(), Arc::clone(&s3));

            assert_eq!(resumed_successor(&restarted, &r1).as_deref(), Some(third));
            let _ = s3.archive();
        }

        #[test]
        fn live_native_holder_refuses_concurrent_resume_of_same_thread() {
            let state = test_state("live-native-holder");
            let first = launch_session(
                &state,
                "muxloomd-claude-live-1".into(),
                "claude".into(),
                "/tmp".into(),
                "one".into(),
                false,
                // A program that stays up whatever it is handed: `cat` reads
                // `--resume` as a bad option and exits at once, and a first
                // session already dead holds no conversation to refuse over.
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "sleep 30".into(),
                    "--resume".into(),
                    "native-uuid-42".into(),
                ],
                vec![],
                100,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            let err = match launch_session(
                &state,
                "muxloomd-claude-live-2".into(),
                "claude".into(),
                "/tmp/".into(),
                "two".into(),
                false,
                // A program that stays up whatever it is handed: `cat` reads
                // `--resume` as a bad option and exits at once, and a first
                // session already dead holds no conversation to refuse over.
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "sleep 30".into(),
                    "--resume".into(),
                    "native-uuid-42".into(),
                ],
                vec![],
                200,
                80,
                24,
                None,
                None,
                None,
                None,
            ) {
                Ok(_) => panic!("second concurrent resume of live native thread must fail"),
                Err(error) => format!("{error:#}"),
            };
            assert!(err.contains("already open in live session"), "{err}");
            assert!(err.contains("muxloomd-claude-live-1"), "{err}");
            let _ = first.archive();
        }

        #[test]
        fn restricted_subagent_cannot_hijack_stranger_archived_session_via_native_resume_id() {
            let state = test_state("restricted-native-resume");
            // Stranger's archived session holding native thread `native-stranger-1`.
            let stranger = launch_session(
                &state,
                "muxloomd-claude-stranger-1".into(),
                "claude".into(),
                "/tmp".into(),
                "stranger".into(),
                false,
                "/bin/cat".into(),
                vec!["--resume".into(), "native-stranger-1".into()],
                vec![],
                100,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            stranger.archive().unwrap();

            // A restricted subagent started by another parent.
            let subagent = launch_session(
                &state,
                "muxloomd-claude-subagent-1".into(),
                "claude".into(),
                "/tmp".into(),
                "subagent".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                200,
                80,
                24,
                Some("muxloomd-claude-boss-1".into()),
                Some(crate::model::Powers {
                    reach: crate::model::Reach::Parent,
                    launches: vec![AgentKind::Claude],
                    may_reach_person: false,
                }),
                None,
                None,
            )
            .unwrap();

            let err = match launch_session(
                &state,
                "muxloomd-claude-hijack-1".into(),
                "claude".into(),
                "/tmp".into(),
                "hijack".into(),
                false,
                "/bin/cat".into(),
                vec!["--resume".into(), "native-stranger-1".into()],
                vec![],
                300,
                80,
                24,
                Some("muxloomd-claude-subagent-1".into()),
                Some(crate::model::Powers {
                    reach: crate::model::Reach::Parent,
                    launches: vec![AgentKind::Claude],
                    may_reach_person: false,
                }),
                None,
                None,
            ) {
                Ok(_) => panic!("restricted subagent must not hijack stranger archived session"),
                Err(error) => format!("{error:#}"),
            };
            assert!(err.contains("was not started by this session"), "{err}");
            let _ = subagent.archive();
        }

        #[test]
        fn a_record_whose_successor_has_stopped_too_is_let_back() {
            let state = test_state("moved-successor-stopped");
            let previous = "muxloomd-terminal-moved-on-again";
            let successor = "muxloomd-terminal-moved-to-and-stopped";
            let first = launch_session(
                &state,
                previous.into(),
                "terminal".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                444,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            first.archive().unwrap();
            let mut record = first.snapshot();
            drop(first);
            record.dead = true;
            record.pid = None;
            record.resumed_to = Some(successor.into());

            let restarted = restarted_around("moved-successor-stopped-read-back", &record);
            let running = launch_session(
                &restarted,
                successor.into(),
                "terminal".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/echo".into(),
                vec![],
                vec![],
                555,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // The conversation moved on, and then the session it moved to
            // ended of its own accord -- which nobody archived, so it is still
            // sitting in the live map for the resume to walk into. Nothing
            // holds the conversation in two places any more, so what the move
            // was evidence of is over and the record is free to come back.
            // Only a successor still running may refuse one.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !running.snapshot().dead {
                assert!(Instant::now() < deadline, "the successor never ended");
                thread::sleep(Duration::from_millis(20));
            }

            let revived = launch_session(
                &restarted,
                previous.into(),
                "terminal".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                999,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .expect("a record was held shut by a successor that had itself stopped");
            assert_eq!(revived.snapshot().id, previous);
            drop(revived);
            drop(running);
        }

        #[test]
        fn a_live_session_refuses_a_launch_over_its_number() {
            let state = test_state("live-holder-refuse");
            let id = "muxloomd-terminal-live-holder";
            let first = launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                "first".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                111,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let error = match launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                "second".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                999,
                80,
                24,
                None,
                None,
                None,
                None,
            ) {
                Ok(_) => panic!("a live session's number must never be launched over"),
                Err(error) => error,
            };
            assert!(format!("{error:#}").contains("still live"), "{error:#}");
            assert_eq!(first.snapshot().label, "first");
        }

        #[test]
        fn a_conversation_that_ended_on_its_own_is_still_the_one_a_reopen_matches() {
            let state = test_state("reopen-ended");
            let master = "muxloomd-claude-reopen-master";
            let successor = "muxloomd-claude-reopen-successor";
            let old = launch_session(
                &state,
                master.into(),
                "claude".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/echo".into(),
                vec!["--resume".into(), "ses-ended".into()],
                vec![],
                100,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child = launch_session(
                &state,
                "muxloomd-claude-reopen-child".into(),
                "claude".into(),
                "/tmp".into(),
                "worker".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                101,
                80,
                24,
                Some(master.into()),
                None,
                None,
                None,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !old.snapshot().dead {
                assert!(Instant::now() < deadline, "the master never ended");
                thread::sleep(Duration::from_millis(20));
            }
            // Nobody retired it. It stopped by itself, which is the ordinary
            // way an agent's turn runs out.
            assert!(!old.snapshot().archived);
            drop(old);

            let revived = launch_session(
                &state,
                successor.into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec!["--resume".into(), "ses-ended".into()],
                vec![],
                200,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let snapshot = revived.snapshot();
            assert_eq!(
                snapshot.resumed_from.as_deref(),
                Some(master),
                "the reopen never found the conversation its own command line names"
            );
            assert_eq!(snapshot.label, "coordinator");
            assert_eq!(
                child.snapshot().parent.as_deref(),
                Some(successor),
                "the fleet was left hanging off a number that has stopped answering"
            );
        }

        #[test]
        fn a_new_launch_for_an_archived_conversation_takes_its_fleet_and_leaves_an_alias() {
            let state = test_state("compat-alias");
            let master = "muxloomd-claude-compat-master";
            let successor = "muxloomd-claude-compat-successor";
            let old = launch_session(
                &state,
                master.into(),
                "claude".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/cat".into(),
                vec!["--resume".into(), "ses-old".into()],
                vec![],
                100,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let live_child = launch_session(
                &state,
                "muxloomd-claude-compat-live".into(),
                "claude".into(),
                "/tmp".into(),
                "worker-one".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                101,
                80,
                24,
                Some(master.into()),
                None,
                None,
                None,
            )
            .unwrap();
            let archived_child = launch_session(
                &state,
                "muxloomd-claude-compat-arch".into(),
                "claude".into(),
                "/tmp".into(),
                "worker-two".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                102,
                80,
                24,
                Some(master.into()),
                None,
                None,
                None,
            )
            .unwrap();
            archived_child.archive().unwrap();
            drop(archived_child);
            old.archive().unwrap();
            drop(old);

            // The old conversation coming back under a fresh number is the
            // split the alias fields exist to record: the fleet follows the
            // number that answers, and the old record points at it. In this
            // process the archived records still sit in the live map under
            // their archived flag (the persisted map is a restarted daemon's
            // recollection of the same files); both views are what
            // archived_resume_match and reparent_children read.
            let revived = launch_session(
                &state,
                successor.into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec!["--resume".into(), "ses-old".into()],
                vec![],
                200,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let snapshot = revived.snapshot();
            assert_eq!(snapshot.label, "coordinator");
            assert_eq!(snapshot.resumed_from.as_deref(), Some(master));
            // The live child was repointed at the successor.
            assert_eq!(live_child.snapshot().parent.as_deref(), Some(successor));

            // The archived child and the retired master, still in the live
            // map as archived records, took the rewrite too.
            let sessions = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let arch_child = sessions
                .get("muxloomd-claude-compat-arch")
                .expect("the archived child is still recorded here")
                .snapshot();
            assert!(arch_child.archived);
            assert_eq!(arch_child.parent.as_deref(), Some(successor));
            let retired = sessions
                .get(master)
                .expect("the retired master is still recorded here")
                .snapshot();
            assert!(retired.archived);
            assert_eq!(retired.resumed_to.as_deref(), Some(successor));
            drop(sessions);

            // The resumed-successor guard that stops a second fork of one
            // conversation needs the successor to still be live, which this
            // unit harness's /bin/cat stand-in cannot guarantee past its own
            // exit; the guard itself is exercised end-to-end by the control
            // surface test `a_resume_by_muxloom_id_refuses_the_session_that_is_still_live`.
        }

        #[test]
        fn a_failed_resume_onto_a_new_id_leaves_the_archived_fleet_and_alias_alone() {
            let state = test_state("compat-alias-rollback");
            let master = "muxloomd-claude-compat-fail-master";
            let successor = "muxloomd-claude-compat-fail-successor";
            let old = launch_session(
                &state,
                master.into(),
                "claude".into(),
                "/tmp".into(),
                "coordinator".into(),
                false,
                "/bin/cat".into(),
                vec!["--resume".into(), "ses-fail".into()],
                vec![],
                100,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let live_child = launch_session(
                &state,
                "muxloomd-claude-compat-fail-live".into(),
                "claude".into(),
                "/tmp".into(),
                "worker".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                101,
                80,
                24,
                Some(master.into()),
                None,
                None,
                None,
            )
            .unwrap();
            old.archive().unwrap();
            drop(old);
            // The successor's keeper cannot come up at all: a directory sits
            // where its socket would be bound. The launch gets past writing
            // the new record and only then asks for the keeper.
            let blocked = keeper::socket_path_for(&state.paths.keepers, successor);
            fs::create_dir(&blocked).unwrap();

            let error = match launch_session(
                &state,
                successor.into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec!["--resume".into(), "ses-fail".into()],
                vec![],
                200,
                80,
                24,
                None,
                None,
                None,
                None,
            ) {
                Ok(_) => panic!("a launch whose keeper never started has to fail"),
                Err(error) => format!("{error:#}"),
            };
            assert!(
                error.contains("failed to remove stale"),
                "the launch failed for something other than the blocked keeper socket: {error}"
            );

            // Nothing of the split is real: there is no successor session, so
            // the fleet and the alias must not have moved onto its number.
            assert_eq!(
                live_child.snapshot().parent.as_deref(),
                Some(master),
                "a launch that never produced a successor took the fleet with it"
            );
            let sessions = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let retired = sessions
                .get(master)
                .expect("the retired master is still recorded here")
                .snapshot();
            assert_eq!(
                retired.resumed_to, None,
                "the archive names a successor that never existed"
            );
            assert!(
                !sessions.contains_key(successor),
                "the failed launch left a record for the successor it never started"
            );
            drop(sessions);
        }

        #[test]
        fn a_trigger_outlives_the_daemon_that_took_it() {
            let state = test_state("triggers-reload");
            state.save_triggers(&[armed_trigger(false, 5_000, Some(400))]);

            // What a handover leaves behind is a file, so the next generation
            // is the one that has to make sense of it.
            let restarted = DaemonState::new(state.paths.clone(), KeeperMode::InProcess);
            let triggers = restarted
                .triggers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(triggers.len(), 1);
            assert_eq!(restarted.armed.load(Ordering::Relaxed), 1);
            assert_eq!(triggers[0].spec.pattern, "Ready");
            assert_eq!(triggers[0].spec.last_fired_at, Some(400));
            // A restored screen is not a new arrival: whatever is on it when
            // the daemon comes back counts as already seen.
            assert!(triggers[0].matched);
            drop(triggers);

            fs::remove_dir_all(&state.paths.root).ok();
        }

        #[test]
        fn a_trigger_armed_after_a_frame_was_drawn_waits_for_the_next_one() {
            // A session with the pattern already on its screen. Arming against
            // that is the ordinary case - `set_trigger` reads the screen and
            // starts the trigger matched, so the text sitting there is text
            // that was already seen.
            let state = Arc::new(test_state("trigger-freshness"));
            let session = launch_session(
                &state,
                "muxloomd-terminal-trigger-freshness".into(),
                "terminal".into(),
                "/tmp".into(),
                "watched".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                333,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let watched = session.session_id();
            session.record_output(b"Ready\r\n");

            // The state a race would leave behind: the arriving output was
            // drawn into a frame, then the trigger was armed off a newer
            // picture of the screen than that frame holds. Read against the
            // older one, text that was there when it was armed reads as
            // having just turned up.
            let arm = |created_at: u64, matched: bool| {
                let mut spec = armed_trigger(matched, 0, None).spec;
                spec.session_id = watched.clone();
                spec.created_at = created_at;
                *state
                    .triggers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    vec![ArmedTrigger { spec, matched }];
            };
            let notice = || {
                session
                    .notice
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            };

            arm(now_ms() + 60_000, false);
            fire_triggers(&state, &session, &watched);
            assert_eq!(
                notice(),
                None,
                "a trigger younger than the frame must not be judged by it"
            );
            let held = state
                .triggers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(held.len(), 1, "and it must not be spent either");
            assert_eq!(held[0].spec.fires, 0);
            assert!(!held[0].matched, "its own priming is what stands");
            drop(held);

            // Older than the frame, everything else equal, it fires: the guard
            // above is holding back exactly this.
            arm(now_ms() - 60_000, false);
            fire_triggers(&state, &session, &watched);
            assert_eq!(notice().as_deref(), Some("it said ready"));

            discard_root(state.paths.root.clone());
        }

        /// A trigger that types back into a session is the `send_input` tool
        /// in another door, and has to frame its text the same way. Codex and
        /// Claude Code read text and the Enter arriving together as one paste
        /// and absorb the Enter into it as a newline, so a trigger's text is
        /// left sitting in the prompt unsent - on a trigger that has already
        /// fired and been removed, with nobody told.
        #[test]
        fn a_trigger_types_into_a_claude_session_as_a_bracketed_paste() {
            let state = test_state("trigger-paste");
            let root = state.paths.root.clone();
            let id = "muxloomd-terminal-trigger-paste";
            let session = launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                100,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // The runtime the session is recorded as is what decides the
            // framing, and that record is what a trigger acts on. Set here
            // rather than launched as a CLI so the launch does not write a
            // trusted-directory record into the developer's own agent config.
            session
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .kind = "claude".into();
            session.record_output(b"Ready\r\n");

            let text = "please fetch the next page of the report and summarize it for the review";
            let mut spec = armed_trigger(false, 0, None).spec;
            spec.session_id = id.to_string();
            // The case that hurts: the trigger is spent by the firing, so the
            // unsent prompt is the only thing left of it.
            spec.once = true;
            spec.action = TriggerAction::SendInput {
                text: text.into(),
                submit: true,
            };
            *state
                .triggers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = vec![ArmedTrigger {
                spec,
                matched: false,
            }];

            fire_triggers(&state, &session, id);

            // What the trigger typed comes back through the PTY and into the
            // session's log, which is the only witness to the exact bytes.
            let history = session.history_path.clone();
            let expected = format!("\x1b[200~{text}\x1b[201~");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !fs::read(&history)
                .unwrap_or_default()
                .windows(expected.len())
                .any(|window| window == expected.as_bytes())
            {
                assert!(
                    Instant::now() < deadline,
                    "the trigger typed {text:?} unframed: Claude Code reads a long text and the \
                     Enter that followed it as one paste, absorbs the Enter, and leaves the text \
                     unsent in a trigger that is already gone"
                );
                thread::sleep(Duration::from_millis(20));
            }

            discard_root(root);
        }

        #[test]
        fn a_launch_in_flight_lets_a_client_in_but_not_a_handover() {
            let state = test_state("gate-split");
            // What a launch holds while it forks a keeper, seeds the screen and
            // syncs the record to disk.
            let drain_guard = state
                .client_gate
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let launch_guard = state
                .launch_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            // A connection arriving in the middle of that is taken at once.
            let arriving = Arc::clone(&state);
            let taken = thread::spawn(move || register_client(&arriving));
            thread::sleep(Duration::from_millis(200));
            assert!(
                taken.is_finished(),
                "a client arriving during a launch waited for the launch"
            );
            let admitted = taken.join().unwrap();
            assert!(admitted.is_some(), "the client was turned away");

            // The drain still waits for it. Standing down halfway through a
            // launch is the whole reason the gate is there.
            let draining = Arc::clone(&state);
            let handover = thread::spawn(move || prepare_handover(&draining));
            thread::sleep(Duration::from_millis(200));
            assert!(!handover.is_finished(), "a handover cut into a launch");
            drop(launch_guard);
            drop(drain_guard);
            assert!(handover.join().unwrap(), "the handover never went through");
            drop(admitted);
        }

        #[test]
        fn a_forward_to_an_address_that_answers_nothing_gives_up_on_its_own_budget() {
            use std::net::TcpListener;

            // The working path first: a forward that can be made is still made.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let bound = listener.local_addr().unwrap();
            let reached = connect_forward_within(
                &bound.ip().to_string(),
                bound.port(),
                FORWARD_CONNECT_TIMEOUT,
            );
            assert!(
                reached.is_ok(),
                "a reachable forward was refused: {reached:?}"
            );

            // And one that cannot be made comes back on the budget it was
            // given. 192.0.2.1 is TEST-NET-1, which is documentation address
            // space and is routed nowhere: the connect either hangs until the
            // budget runs out, or -- where the host has no route for it at all
            // -- is refused sooner. Either is an answer; what this rules out is
            // the third case, waiting out the operating system's own patience,
            // which is over a minute here and blocks the frame loop for all of
            // it.
            let started = Instant::now();
            let answer = connect_forward_within("192.0.2.1", 9, Duration::from_millis(150));
            let waited = started.elapsed();
            assert!(answer.is_err(), "an address routed nowhere was reached");
            assert!(
                waited < Duration::from_secs(5),
                "a forward nobody answers held the frame loop for {waited:?}"
            );
        }

        #[test]
        fn a_stamp_already_waited_out_is_not_waited_out_again() {
            let root = PathBuf::from("/tmp").join(format!(
                "mxl-settle-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos()
            ));
            let paths = DaemonPaths::under(root);
            paths.prepare().unwrap();
            // A stamp this build outranks, so the answer is always "not
            // current" and what is being measured is only the waiting.
            let old = format!("0.0.1:protocol-1:local:local:settle-{}", std::process::id());
            fs::write(&paths.generation, &old).unwrap();

            let asked = |paths: &DaemonPaths| {
                let started = Instant::now();
                let current = generation_is_current_after_settling(paths);
                assert!(!current, "a stamp this build outranks read as current");
                started.elapsed()
            };

            let first = asked(&paths);
            assert!(
                first >= GENERATION_SETTLE,
                "the first ask did not wait for the stamp to settle: {first:?}"
            );
            let second = asked(&paths);
            assert!(
                second < GENERATION_SETTLE,
                "a stamp already waited out was waited out again: {second:?}"
            );

            // A different stamp is a different question, and gets the wait.
            fs::write(&paths.generation, format!("{old}-again")).unwrap();
            let third = asked(&paths);
            assert!(
                third >= GENERATION_SETTLE,
                "a stamp nobody has waited out was answered from memory: {third:?}"
            );
        }

        #[test]
        fn a_screen_that_has_not_moved_is_laid_out_as_text_once() {
            let state = test_state("screen-cache");
            let id = "muxloomd-terminal-cache-1";
            launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                "still".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                224,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let session = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(id)
                .map(Arc::clone)
                .unwrap();

            // Holding the screen is how the question gets asked: a reading that
            // walks the grid has to wait here, and one served from the last
            // walk does not.
            let read_while = |session: &Arc<ManagedSession>| {
                let held = session
                    .screen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let probe = Arc::clone(session);
                let reading = thread::spawn(move || probe.visible_screen());
                thread::sleep(Duration::from_millis(200));
                let walked = !reading.is_finished();
                drop(held);
                (walked, reading.join().unwrap())
            };

            let first = session.visible_screen();
            let (walked, again) = read_while(&session);
            assert!(!walked, "a screen that had not moved was walked again");
            assert_eq!(&*first, &*again, "and the second reading differed");

            // Output moves the grid, and the next reading has to go and look.
            session.record_output(b"cached-screen-probe\r\n");
            let (walked, after) = read_while(&session);
            assert!(walked, "a screen that moved was served from the last walk");
            assert!(
                after.contains("cached-screen-probe"),
                "the fresh reading missed what arrived: {after:?}"
            );

            // And a reflow rewrites every row, so it counts as moving the grid
            // every bit as much as output does.
            session.resize(100, 30).ok();
            let (walked, _) = read_while(&session);
            assert!(walked, "a reflowed screen was served from the last walk");
        }

        #[test]
        fn a_stopped_session_is_read_off_its_screen_once_and_never_again() {
            let state = test_state("settled-screen");
            let id = "muxloomd-terminal-settled-1";
            launch_session(
                &state,
                id.into(),
                "terminal".into(),
                "/tmp".into(),
                "over".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                222,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let session = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(id)
                .map(Arc::clone)
                .unwrap();

            // Move the grid, then hold the screen: a reading that has to go and
            // look waits here, and one that will not look does not. Moving it
            // first is what rules out the other reason not to look, which is
            // that the last walk is still good -- see
            // [`a_screen_that_has_not_moved_is_laid_out_as_text_once`].
            let drawn_after_moving = |session: &Arc<ManagedSession>, mark: &[u8]| {
                session.record_output(mark);
                let held = session
                    .screen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let probe = Arc::clone(session);
                let reading = thread::spawn(move || probe.snapshot());
                thread::sleep(Duration::from_millis(200));
                let waited = !reading.is_finished();
                drop(held);
                reading.join().unwrap();
                waited
            };

            // A running session is read off its screen every time it moves,
            // because its screen is what it is doing now.
            assert!(
                drawn_after_moving(&session, b"one\r\n"),
                "a running session is drawn"
            );

            // Stopped, nothing will paint it again. The next reading still
            // takes the picture -- and it is the last one that ever will.
            session.archived.store(true, Ordering::Relaxed);
            assert!(
                drawn_after_moving(&session, b"two\r\n"),
                "the final reading is still taken off the screen"
            );
            assert!(
                !drawn_after_moving(&session, b"three\r\n"),
                "a session nothing can paint was laid out as text again"
            );

            // Death is the same door, and marking it walks through the final
            // reading itself: persisting the record is what takes it.
            let other = "muxloomd-terminal-settled-2";
            launch_session(
                &state,
                other.into(),
                "terminal".into(),
                "/tmp".into(),
                "over".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                223,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let other = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(other)
                .map(Arc::clone)
                .unwrap();
            other.mark_dead();
            assert!(
                !drawn_after_moving(&other, b"four\r\n"),
                "a dead session was laid out as text again"
            );
            assert!(other.snapshot().dead, "and it is still the same record");
        }

        #[test]
        fn a_repeating_round_is_answered_with_what_is_running_and_not_the_archive() {
            // A machine with a conversation behind it: one record put down, and
            // a daemon starting on top of it.
            let initial = test_state("live-only");
            let paths = initial.paths.clone();
            drop(initial);
            let put_down = "muxloomd-terminal-1700000111-9-1";
            let mut retired = live_metadata(put_down, "terminal", None);
            retired.dead = true;
            retired.archived = true;
            retired.archived_at = Some(1);
            retired.working = false;
            persist_session_metadata(&paths.sessions.join(format!("{put_down}.json")), &retired)
                .unwrap();
            fs::write(
                paths.history.join(format!("{put_down}.ansi")),
                b"yesterday\n",
            )
            .unwrap();

            // Nothing running can change that record, which is why a round
            // watching what is running has no use for it.
            let state = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            assert!(
                state
                    .persisted_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains_key(put_down),
                "the archived record has to be in the archive for this to say anything"
            );
            let running = "muxloomd-terminal-live-only-now";
            launch_session(
                &state,
                running.into(),
                "terminal".into(),
                "/tmp".into(),
                "today".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                222,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            let (mut client, server) = UnixStream::pair().unwrap();
            let serve = Arc::clone(&state);
            let handle = thread::spawn(move || serve_client(server, serve));
            let mut ask = |request_id: u64, live_only: bool, only: Option<&str>| {
                Frame::json(
                    FrameKind::Request,
                    0,
                    request_id,
                    &DaemonRequest::ListSessions {
                        live_only,
                        only: only.map(str::to_string),
                    },
                )
                .unwrap()
                .write_to(&mut client)
                .unwrap();
                loop {
                    let frame = Frame::read_from(&mut client).unwrap().unwrap();
                    if frame.kind != FrameKind::Response || frame.request_id != request_id {
                        continue;
                    }
                    match frame.decode_json::<DaemonResponse>().unwrap() {
                        DaemonResponse::Sessions { sessions } => {
                            return sessions
                                .into_iter()
                                .map(|session| session.id)
                                .collect::<Vec<_>>();
                        }
                        response => panic!("unexpected response {response:?}"),
                    }
                }
            };

            // What a dashboard asks several times a second, and what it costs:
            // one record, not one per conversation the machine has ever held.
            assert_eq!(ask(20, true, None), vec![running.to_string()]);
            // Asked for the whole list, the answer still holds the archive - an
            // older client sends no flag at all and must keep seeing it.
            let mut everything = ask(21, false, None);
            everything.sort();
            assert_eq!(everything, vec![put_down.to_string(), running.to_string()]);

            // What a wait asks once a second for a minute: the one session it
            // is watching, and not the rest of the machine drawn and
            // classified to be thrown away.
            assert_eq!(ask(22, true, Some(running)), vec![running.to_string()]);
            // An id that is running is answered without the archive being
            // opened, and one that is only in the archive is still found by a
            // round that asked for it - that is the round a wait ends on.
            assert_eq!(ask(23, true, Some(put_down)), Vec::<String>::new());
            assert_eq!(ask(24, false, Some(put_down)), vec![put_down.to_string()]);
            assert_eq!(ask(25, false, Some(running)), vec![running.to_string()]);
            // An id nobody holds is nothing, not everybody.
            assert_eq!(
                ask(26, false, Some("no-such-session")),
                Vec::<String>::new()
            );

            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn one_socket_multiplexes_out_of_order_requests_and_chunked_shell_output() {
            let (mut client, server) = UnixStream::pair().unwrap();
            let state = test_state("multiplex");
            let handle = thread::spawn(move || serve_client(server, state));

            Frame::json(FrameKind::Request, 0, 10, &DaemonRequest::Ping)
                .unwrap()
                .write_to(&mut client)
                .unwrap();
            Frame::json(
                FrameKind::Request,
                0,
                11,
                &DaemonRequest::RunShell {
                    script: "printf shell-output; printf shell-error >&2; exit 7".into(),
                    environment: vec![],
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();

            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut ping = false;
            let mut exit = None;
            while !ping || exit.is_none() {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Data && frame.request_id == 11 {
                    match frame.stream_id {
                        stream::STDOUT => stdout.extend(frame.decoded_payload().unwrap()),
                        stream::STDERR => stderr.extend(frame.decoded_payload().unwrap()),
                        _ => panic!("unexpected stream"),
                    }
                } else if frame.kind == FrameKind::Response {
                    match frame.decode_json::<DaemonResponse>().unwrap() {
                        DaemonResponse::Pong { .. } => ping = true,
                        DaemonResponse::ShellComplete { exit_code } => exit = Some(exit_code),
                        response => panic!("unexpected response {response:?}"),
                    }
                }
            }
            assert_eq!(stdout, b"shell-output");
            assert_eq!(stderr, b"shell-error");
            assert_eq!(exit, Some(7));
            drop(client);
            handle.join().unwrap().unwrap();
        }

        #[test]
        fn a_failing_stream_reply_keeps_the_multiplexed_connection_alive() {
            // One bad open must not tear the whole client connection down: an
            // unknown session id answers with a per-stream error, and the next
            // request still gets its reply on the same socket. Before the
            // isolation this returned an error straight up the frame loop and
            // closed the connection, killing every other live stream and
            // forcing a seconds-long re-dial on the next operation.
            let (mut client, server) = UnixStream::pair().unwrap();
            let state = test_state("stream-isolation");
            let handle = thread::spawn(move || serve_client(server, state));

            Frame::json(
                FrameKind::OpenStream,
                99,
                0,
                &OpenStream::Pty {
                    session_id: "no-such-session".into(),
                    columns: 80,
                    rows: 24,
                    scrollback_rows: 0,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();

            let reply = Frame::read_from(&mut client).unwrap().unwrap();
            assert_eq!(
                reply.kind,
                FrameKind::Error,
                "the bad open is an error reply"
            );
            assert_eq!(
                reply.stream_id, 99,
                "the error names the stream that failed"
            );
            match reply.decode_json::<DaemonResponse>().unwrap() {
                DaemonResponse::Error { message } => {
                    assert!(
                        message.contains("no-such-session") || message.contains("session"),
                        "the message names the failed stream: {message}"
                    );
                }
                response => panic!("expected an error, got {response:?}"),
            }

            // The connection is still alive: the same client is served again.
            Frame::json(FrameKind::Request, 0, 8, &DaemonRequest::Ping)
                .unwrap()
                .write_to(&mut client)
                .unwrap();
            let mut pong = false;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !pong && std::time::Instant::now() < deadline {
                if let Some(frame) = Frame::read_from(&mut client).unwrap() {
                    if frame.kind == FrameKind::Response && frame.request_id == 8 {
                        assert!(
                            matches!(
                                frame.decode_json::<DaemonResponse>().unwrap(),
                                DaemonResponse::Pong { .. }
                            ),
                            "the connection must survive the failed stream"
                        );
                        pong = true;
                    }
                }
            }
            assert!(pong, "the ping after the failed stream must be answered");
            drop(client);
            handle.join().unwrap().unwrap();
        }

        #[test]
        fn a_session_started_by_an_agent_is_recorded_under_it() {
            let state = test_state("subagent");
            let root = state.paths.root.clone();
            let start = |id: &str, parent: Option<&str>| {
                launch_session(
                    &state,
                    id.into(),
                    "terminal".into(),
                    "/tmp".into(),
                    id.into(),
                    false,
                    "/bin/cat".into(),
                    vec![],
                    vec![],
                    1,
                    80,
                    24,
                    parent.map(Into::into),
                    None,
                    None,
                    None,
                )
                .unwrap()
            };

            let lead = start("muxloomd-terminal-lead", None);
            // A person's session belongs to nobody.
            assert_eq!(lead.snapshot().parent, None);

            let child = start("muxloomd-terminal-child", Some("muxloomd-terminal-lead"));
            assert_eq!(
                child.snapshot().parent.as_deref(),
                Some("muxloomd-terminal-lead")
            );
            // And it survives the daemon that recorded it: a tree that only
            // existed in memory would come back flat after every restart.
            let reloaded: DaemonSession = serde_json::from_str(
                &fs::read_to_string(state.paths.sessions.join("muxloomd-terminal-child.json"))
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(reloaded.parent.as_deref(), Some("muxloomd-terminal-lead"));

            // A parent naming itself is not a tree, and is dropped rather than
            // refused: the launch is fine, only the claim about it is not.
            let loop_back = start("muxloomd-terminal-loop", Some("muxloomd-terminal-loop"));
            assert_eq!(loop_back.snapshot().parent, None);

            // The parent it names does not have to be a session this daemon
            // holds — an agent on another machine is still the agent whose
            // work this is.
            let far = start("muxloomd-terminal-far", Some("muxloomd-claude-elsewhere"));
            assert_eq!(
                far.snapshot().parent.as_deref(),
                Some("muxloomd-claude-elsewhere")
            );

            // Which piece of work each of them is part of, which is what the
            // task scope on the board is keyed by.
            let grandchild = start(
                "muxloomd-terminal-grandchild",
                Some("muxloomd-terminal-child"),
            );
            assert_eq!(
                task_root(&state, "muxloomd-terminal-lead", None),
                "muxloomd-terminal-lead"
            );
            for under in ["muxloomd-terminal-child", "muxloomd-terminal-grandchild"] {
                assert_eq!(
                    task_root(&state, under, session_parent(&state, under).as_deref()),
                    "muxloomd-terminal-lead",
                    "{under} should belong to the task its chain hangs off"
                );
            }
            // A chain that leaves this machine stops at the last id there is
            // anything to resolve — which is the id the other machine names
            // too, so both halves of the task agree on it.
            assert_eq!(
                task_root(
                    &state,
                    "muxloomd-terminal-far",
                    Some("muxloomd-claude-elsewhere")
                ),
                "muxloomd-claude-elsewhere"
            );

            for session in [lead, child, loop_back, far, grandchild] {
                session.stop().ok();
            }
            fs::remove_dir_all(&root).ok();
        }

        #[test]
        fn send_input_types_into_the_pty_without_attaching_a_stream() {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let state = test_state("send-input");
            let root = state.paths.root.clone();
            let server_state = Arc::clone(&state);
            let handle = thread::spawn(move || serve_client(server, server_state));

            let session = launch_session(
                &state,
                "muxloomd-terminal-send-input".into(),
                "terminal".into(),
                "/tmp".into(),
                "send input".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let before = session.snapshot();

            Frame::json(
                FrameKind::Request,
                0,
                20,
                &DaemonRequest::Hello {
                    client_version: env!("CARGO_PKG_VERSION").into(),
                    protocol_version: PROTOCOL_VERSION,
                    capabilities: Vec::new(),
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 20 {
                    match frame.decode_json::<DaemonResponse>().unwrap() {
                        DaemonResponse::Hello { capabilities, .. } => {
                            assert!(capabilities.iter().any(|it| it == "send-input-v1"));
                        }
                        response => panic!("unexpected hello response {response:?}"),
                    }
                    break;
                }
            }

            Frame::json(
                FrameKind::Request,
                0,
                21,
                &DaemonRequest::SendInput {
                    session_id: "muxloomd-terminal-send-input".into(),
                    bytes: b"send-input-probe\r".to_vec(),
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 21 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }

            let probe = b"send-input-probe";
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut output = Vec::new();
            while Instant::now() < deadline {
                output = history_tail(&session.history_path, RECENT_OUTPUT_LIMIT as u64)
                    .unwrap_or_default();
                if output.windows(probe.len()).any(|window| window == probe) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            assert!(
                output.windows(probe.len()).any(|window| window == probe),
                "typed bytes must reach the PTY output"
            );
            // Typing must not resize the session the way an attach would.
            let after = session.snapshot();
            assert_eq!(
                (before.pid, session.columns.load(Ordering::Relaxed)),
                (after.pid, 80)
            );

            Frame::json(
                FrameKind::Request,
                0,
                22,
                &DaemonRequest::SendInput {
                    session_id: "muxloomd-terminal-send-input-missing".into(),
                    bytes: b"x".to_vec(),
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 22 {
                    match frame.decode_json::<DaemonResponse>().unwrap() {
                        DaemonResponse::Error { message } => {
                            assert!(message.contains("unknown daemon session"));
                        }
                        response => panic!("unexpected response {response:?}"),
                    }
                    break;
                }
            }

            session.archive().unwrap();
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(root);
        }

        #[test]
        fn a_handover_a_second_client_defers_still_happens_once_nothing_is_in_hand() {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let state = test_state("handover");
            let server_state = Arc::clone(&state);
            let handle = thread::spawn(move || serve_client(server, server_state));

            assert!(daemon_is_idle_for_handover(&mut client).unwrap());
            Frame::json(
                FrameKind::Request,
                0,
                70,
                &DaemonRequest::Launch {
                    session_id: "muxloomd-terminal-handover".into(),
                    kind: "terminal".into(),
                    path: "/tmp".into(),
                    label: "handover guard".into(),
                    temporary: false,
                    executable: "/bin/cat".into(),
                    args: vec![],
                    environment: vec![],
                    created_at: 1,
                    columns: 80,
                    rows: 24,
                    parent: None,
                    powers: None,
                    initial_prompt: None,
                    first_prompt: None,
                    profile: None,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 70 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Launched { .. }
                    ));
                    break;
                }
            }
            // The client-side probe used against legacy daemons still reports
            // live sessions: an old daemon really cannot hand them over.
            assert!(!daemon_is_idle_for_handover(&mut client).unwrap());

            // A second client defers the handover; a live keeper-owned session
            // does not — it transfers to the next generation.
            let (second, server) = UnixStream::pair().unwrap();
            let second_state = Arc::clone(&state);
            let second_handle = thread::spawn(move || serve_client(server, second_state));
            let deadline = Instant::now() + Duration::from_secs(3);
            while state.clients.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(!prepare_handover(&state));

            // Deferred, not refused. Neither client is waiting on an answer or
            // watching a screen, so the daemon stands down of its own accord
            // and leaves the next generation to adopt the session — even
            // though the second client is still sitting there, which is what
            // an agent's MCP bridge does for as long as the agent runs.
            let deadline = Instant::now() + RETIREMENT_DEADLINE;
            while !state.shutdown.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            assert!(
                state.draining.load(Ordering::Acquire) && state.shutdown.load(Ordering::Acquire),
                "a second client must postpone the handover, not cancel it"
            );
            drop(second);
            second_handle.join().unwrap().unwrap();

            let (mut rejected, server) = UnixStream::pair().unwrap();
            let draining_state = Arc::clone(&state);
            let rejected_handle = thread::spawn(move || serve_client(server, draining_state));
            let mut byte = [0_u8; 1];
            assert_eq!(rejected.read(&mut byte).unwrap(), 0);
            rejected_handle.join().unwrap().unwrap();
            drop(client);
            handle.join().unwrap().unwrap();
            for session in state
                .sessions
                .lock()
                .unwrap()
                .values()
                .cloned()
                .collect::<Vec<_>>()
            {
                session.stop().unwrap();
            }
        }

        /// Two builds that each believe they are the current one would take
        /// turns retiring each other for as long as both are in use, and every
        /// turn costs every attached client its connection. So they are
        /// ordered: the package version first, then how many commits are
        /// behind the build, with a build made by hand in front of every
        /// numbered one of its version and a build too old to say behind them
        /// all.
        #[test]
        fn generations_of_one_version_are_ordered_by_where_they_came_from() {
            let rank = |stamp: &str| generation_rank(stamp).unwrap();
            let legacy = rank("0.5.4:protocol-3:abc123");
            let release = rank("0.5.4:protocol-3:abc123:1200");
            let nightly = rank("0.5.4:protocol-3:def456:1300");
            let handmade = rank("0.5.4:protocol-3:local:local");
            let next = rank("0.5.5:protocol-3:ghi789:1400");

            assert!(legacy < release, "a build from before the order yields");
            assert!(release < nightly, "a later commit count is a later build");
            assert!(nightly < handmade, "a build made by hand is meant to win");
            assert!(handmade < next, "but never against a later version");
        }

        #[test]
        fn a_handover_is_asked_for_only_by_a_build_that_outranks_the_running_one() {
            let current = current_generation();
            assert!(!should_replace_generation(&current), "itself");
            assert!(
                !should_replace_generation(&format!("{current}\n")),
                "the stamp is read back off disk, newline and all"
            );
            assert!(
                !should_replace_generation("999.0.0:protocol-3:abc123:99999"),
                "a build this one cannot be newer than keeps its place"
            );
            assert!(should_replace_generation("0.0.1:protocol-1:abc123:1"));
            assert!(
                should_replace_generation("0.0.1:protocol-1:abc123"),
                "a daemon from before generations were ordered still yields"
            );

            // Same rank, different copy of the same hand-made file: two
            // compiles of one tree, and handing over is the whole point of
            // rebuilding.
            let mine = "0.5.5:protocol-1:local:local:muxloomd@200-2";
            assert!(generation_makes_way(
                "0.5.5:protocol-1:local:local:muxloomd@100-1",
                mine
            ));
        }

        /// Nothing CI does not fill in tells two hand-made builds apart, and
        /// nobody builds by hand except to run what they just changed. Without
        /// the file's own identity in the stamp both compiles say `local:local`
        /// and the daemon from before the change serves on.
        #[test]
        fn two_builds_of_one_tree_are_told_apart_by_the_file_each_one_is() {
            let current = current_generation();
            let fields: Vec<&str> = current.split(':').collect();
            assert_eq!(fields.len(), 5, "{current}");
            let running = std::env::current_exe().expect("this test is a file somewhere");
            assert_eq!(
                Some(format!(
                    "{}@{}",
                    running.file_name().unwrap().to_string_lossy(),
                    crate::daemon::file_identity(&running).unwrap()
                )),
                Some(fields[4].to_string()),
                "the last field names the running executable and says which copy"
            );
            assert_eq!(
                crate::daemon::stamped_executable_name(&current),
                running.file_name().unwrap().to_str(),
                "and the name can be read back out of it"
            );

            // What a rebuild of the same tree looks like: everything CI would
            // have stamped is identical, the file is called the same thing, and
            // only the copy has moved on.
            let rebuilt = format!(
                "{}:protocol-1:local:local:muxloomd@1-1",
                env!("CARGO_PKG_VERSION")
            );
            let mine = format!(
                "{}:protocol-1:local:local:muxloomd@2-2",
                env!("CARGO_PKG_VERSION")
            );
            assert!(
                generation_makes_way(&rebuilt, &mine),
                "a daemon running the file this build replaced makes way"
            );
            assert_eq!(
                generation_rank(&rebuilt),
                generation_rank(&mine),
                "and it is still the same rank, so it asks rather than insists"
            );
            assert!(!outranks_running_generation(&rebuilt));
        }

        /// The pair every machine runs: a controller and the companion beside
        /// it, cut from one commit, ranking equal, and two different files. A
        /// stamp that said only which copy was running made each of them read
        /// the other's daemon as a rebuild of its own — so the dashboard retired
        /// what the MCP servers had started and the MCP servers retired what the
        /// dashboard started back, hundreds of times over one day, every one of
        /// them dropping every attached client and losing everything the daemon
        /// had worked out about the sessions it held.
        #[test]
        fn the_controller_and_the_companion_beside_it_leave_each_other_alone() {
            for (id, height) in [("aaac2e0", "265"), ("local", "local")] {
                let stamp = |file: &str| format!("0.5.5:protocol-1:{id}:{height}:{file}");
                let controller = stamp("muxloom@14772976-1788000000000");
                let companion = stamp("muxloomd@7825712-1788000000000");
                assert!(
                    !generation_makes_way(&controller, &companion),
                    "{height}: the companion must not retire the controller's daemon"
                );
                assert!(
                    !generation_makes_way(&companion, &controller),
                    "{height}: nor the controller the companion's"
                );
            }

            // Nor may a file that cannot name itself claim to be anyone's
            // rebuild: a package manager that replaced both of them mid-life
            // leaves two stamps saying `unknown`, and reading those as copies
            // of one file is the same fight by another name.
            let replaced =
                |id: &str, height: &str| format!("0.5.5:protocol-1:{id}:{height}:unknown");
            assert!(!generation_makes_way(
                &replaced("aaac2e0", "local"),
                &replaced("4013819", "local")
            ));
            assert!(
                generation_makes_way(&replaced("aaac2e0", "265"), &replaced("4013819", "local")),
                "a build that genuinely outranks it still says so"
            );
        }

        /// Two copies of the exact same `muxloomd` binary (for example Homebrew's
        /// install and `~/.local/share/muxloom/bin/muxloomd`) may differ by a few
        /// milliseconds in mtime; hashing the contents ensures they carry one
        /// identity and never trigger handover ping-pong.
        #[test]
        fn identical_copies_at_different_mtimes_share_one_file_identity() {
            let root = PathBuf::from("/tmp").join(format!(
                "mxl-ident-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::create_dir_all(&root).unwrap();
            let first = root.join("muxloomd-a");
            let second = root.join("muxloomd-b");
            let changed = root.join("muxloomd-c");
            fs::write(&first, b"identical-muxloomd-binary-bytes").unwrap();
            thread::sleep(Duration::from_millis(20));
            fs::write(&second, b"identical-muxloomd-binary-bytes").unwrap();
            fs::write(&changed, b"different-muxloomd-binary-bytes").unwrap();

            let id_first = crate::daemon::file_identity(&first).unwrap();
            let id_second = crate::daemon::file_identity(&second).unwrap();
            let id_changed = crate::daemon::file_identity(&changed).unwrap();
            assert_eq!(
                id_first, id_second,
                "identical bytes must produce identical stamps"
            );
            assert_ne!(
                id_first, id_changed,
                "modified bytes must produce a different stamp"
            );

            let stamp_a = format!("0.5.6:protocol-1:local:local:muxloomd@{id_first}");
            let stamp_b = format!("0.5.6:protocol-1:local:local:muxloomd@{id_second}");
            let stamp_c = format!("0.5.6:protocol-1:local:local:muxloomd@{id_changed}");
            assert!(!generation_makes_way(&stamp_a, &stamp_b));
            assert!(generation_makes_way(&stamp_a, &stamp_c));

            let _ = fs::remove_dir_all(&root);
        }

        /// A keeper reached through a symlink chain longer than macOS's 104-byte
        /// `sockaddr_un.sun_path` limit (such as a profile sandbox whose `.local`
        /// symlinks back to the real home) must collapse to the shorter canonical
        /// socket path and still be adopted.
        #[test]
        fn connect_keeper_shortens_symlinked_long_socket_path() {
            let state = test_state("long-sock");
            let paths = state.paths.clone();
            let session_id = "muxloomd-terminal-1700000000-9-91";
            let launched = launch_session(
                &state,
                session_id.into(),
                "terminal".into(),
                "/tmp".into(),
                "symlink socket test".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                5,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let real_socket = keeper::socket_path_for(&paths.keepers, session_id);
            assert!(real_socket.exists());

            // Build a symlink path to the keepers directory that exceeds 104 bytes.
            let long_dir = paths.root.join(
                "profiles/very-long-profile-name-exceeding-sun-path-limit/.local/state/muxloom",
            );
            fs::create_dir_all(long_dir.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&paths.root, &long_dir).unwrap();
            let long_socket = long_dir
                .join("keepers")
                .join(real_socket.file_name().unwrap());
            assert!(
                long_socket.as_os_str().len() >= 104,
                "test path must exceed sun_path limit: {}",
                long_socket.display()
            );

            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            let adopted = adopt_keeper_session(&restarted, session_id, &long_socket)
                .expect("canonicalizing symlinked keeper path must allow adoption");
            assert!(adopted, "live keeper must be adopted, not retired");
            assert!(real_socket.exists(), "socket must remain intact");

            daemon_session(&restarted, session_id)
                .unwrap()
                .stop()
                .unwrap();
            discard_root(paths.root);
        }

        /// When connecting to a keeper fails for a reason that does not prove
        /// the keeper exited (such as a path-length `InvalidInput` error),
        /// `adopt_keeper_session` must leave the socket file intact and report
        /// the error instead of unlinking a live keeper's socket and archiving
        /// the session.
        #[test]
        fn adopt_keeper_session_does_not_unlink_socket_on_non_gone_connect_error() {
            let state = test_state("keep-sock");
            let paths = state.paths.clone();
            let session_id = "muxloomd-terminal-1700000000-9-92";
            // Create a real directory (not a symlink) whose path exceeds 104 bytes
            // so canonicalization cannot shrink it below SUN_LEN.
            let deep = paths.root.join(
                "aaaaaaaaaa/bbbbbbbbbb/cccccccccc/dddddddddd/eeeeeeeeee/ffffffffff/gggggggggg",
            );
            fs::create_dir_all(&deep).unwrap();
            let unreachable_socket = deep.join("1234567890abcdef.sock");
            fs::write(&unreachable_socket, b"sentinel").unwrap();
            assert!(unreachable_socket.as_os_str().len() >= 104);

            let result = adopt_keeper_session(&state, session_id, &unreachable_socket);
            assert!(
                result.is_err(),
                "path-too-long must surface as an error, not a quiet retirement"
            );
            assert!(
                unreachable_socket.exists(),
                "a non-gone connect error must never unlink the socket file"
            );

            discard_root(paths.root);
        }

        /// Asking is not the same as being allowed to insist. Equal rank asks
        /// and waits; only a build that actually outranks the one running may
        /// end the argument, because only there is somebody being upgraded.
        #[test]
        fn only_a_build_that_outranks_the_running_one_may_stop_it() {
            let current = current_generation();
            assert!(!outranks_running_generation(&current), "itself");
            assert!(outranks_running_generation("0.0.1:protocol-1:abc123:1"));
            assert!(
                outranks_running_generation("0.5.4:protocol-1:96012c2"),
                "the stamp a daemon from before heights were recorded leaves"
            );
            assert!(!outranks_running_generation(
                "999.0.0:protocol-3:abc123:99999"
            ));
            assert!(
                outranks_running_generation(""),
                "no stamp at all predates generations, and every build outranks that"
            );

            // Two compiles of one tree are the same rank, and the same rank
            // never insists: they replace each other all day and neither gets
            // to shoot the other.
            let mut fields: Vec<&str> = current.split(':').collect();
            fields[2] = "a-different-commit";
            assert!(
                !outranks_running_generation(&fields.join(":")),
                "same rank, different build: ask, do not insist"
            );
        }

        /// The escalation a fleet on nightlies needs. Every build between two
        /// releases carries one version number, so while only the version was
        /// compared a daemon six weeks behind read as an equal: the patience
        /// clock never started, and the only way past a daemon that kept
        /// deferring was somebody pressing the forced-update key on each
        /// machine in turn.
        #[test]
        fn a_later_nightly_of_one_version_outranks_an_earlier_one() {
            let earlier = generation_rank("0.5.5:protocol-1:aaac2e0:265:1-1");
            let later = generation_rank("0.5.5:protocol-1:3af6b11:287:1-1");
            assert!(earlier < later);

            // And a build somebody compiled by hand sits above every numbered
            // build of its version, so a working tree may retire the release
            // installed beside it and not the other way about.
            let by_hand = generation_rank("0.5.5:protocol-1:local:local:1-1");
            assert!(later < by_hand);
        }

        /// The ask has to survive the client that made it: every bridge and
        /// every MCP call is a new process, so patience kept in memory would
        /// restart from zero each time and never run out.
        #[test]
        fn the_ask_to_make_way_is_remembered_across_the_clients_that_make_it() {
            let root = std::env::temp_dir().join(format!(
                "muxloomd-ask-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let paths = DaemonPaths::under(root.clone());
            paths.prepare().unwrap();

            // Nothing running yet: no stamp is a daemon from before there were
            // any, and it gets asked like every other.
            assert_eq!(handover_ask_age(&paths), Some(Duration::ZERO));
            assert!(!handover_is_overdue(&paths));

            fs::write(&paths.generation, "0.5.4:protocol-1:96012c2\n").unwrap();
            assert_eq!(handover_ask_age(&paths), Some(Duration::ZERO));
            let noted = fs::read_to_string(&paths.handover).unwrap();
            assert!(
                noted.starts_with("0.5.4:protocol-1:96012c2\t"),
                "the ask names the generation it is about: {noted}"
            );

            // A second client finds the first client's ask rather than making
            // its own, which is what lets the wait actually accumulate.
            let long_ago = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                - (HANDOVER_PATIENCE.as_millis() as u64 + 1_000);
            fs::write(
                &paths.handover,
                format!("0.5.4:protocol-1:96012c2\t{long_ago}"),
            )
            .unwrap();
            assert!(handover_is_overdue(&paths));

            // Another daemon took over in the meantime: the wait is about the
            // one that was refusing, so it starts again for the new one.
            fs::write(&paths.generation, "0.5.4:protocol-1:something-else\n").unwrap();
            assert_eq!(handover_ask_age(&paths), Some(Duration::ZERO));
            assert!(!handover_is_overdue(&paths));

            // A build this one cannot be newer than is never asked at all, so
            // there is nothing to grow overdue.
            fs::write(&paths.generation, "999.0.0:protocol-3:abc123:99999\n").unwrap();
            assert_eq!(handover_ask_age(&paths), None);
            assert!(!handover_is_overdue(&paths));

            forget_handover_ask(&paths);
            assert!(!paths.handover.exists());

            fs::remove_dir_all(&root).ok();
        }

        /// A handover the asking client never hears about still has to happen.
        /// By the time the daemon answers it has already stopped taking work,
        /// so if the answer cannot be delivered it must go anyway: a daemon
        /// left alive and draining refuses every later launch, and its callers
        /// spend the rest of its life on the compatibility fallback.
        #[test]
        fn an_accepted_handover_stops_the_daemon_even_when_the_answer_is_lost() {
            let (client, server) = UnixStream::pair().unwrap();
            let state = test_state("handover-hangup");
            // The sole client the handover requires, counted exactly as
            // serve_client counts it on the way in.
            state.clients.store(1, Ordering::Relaxed);
            // The request has already been read; only the answer has nowhere
            // left to go.
            drop(client);
            let writer = Arc::new(Mutex::new(server));
            let delivered = handle_request(&writer, &state, 71, DaemonRequest::PrepareHandover);
            assert!(
                delivered.is_err(),
                "this test is about a lost answer, so writing one must fail"
            );
            assert!(
                state.draining.load(Ordering::Acquire),
                "a sole client's handover request must be accepted"
            );
            assert!(
                state.shutdown.load(Ordering::Acquire),
                "a daemon that accepted a handover must stop even if the answer never arrived"
            );
        }

        /// A machine is told the channels once and remembers them. The file is
        /// where an agent here looks when it has something to tell a human, so
        /// it has to outlive the daemon that was handed it — and it has to be
        /// unreadable to everyone else, because it holds an app secret.
        #[test]
        fn a_pushed_channel_set_is_kept_privately_and_answered_without_its_secret() {
            use crate::channel::{ChannelBinding, ChannelKind};

            let (mut client, server) = UnixStream::pair().unwrap();
            let state = test_state("channels");
            let writer = Arc::new(Mutex::new(server));
            let answer = |client: &mut UnixStream, id: u64| loop {
                let frame = Frame::read_from(client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == id {
                    return frame.decode_json::<DaemonResponse>().unwrap();
                }
            };
            let set = ChannelSet {
                revision: 4,
                bindings: vec![ChannelBinding {
                    id: "lark-1".into(),
                    kind: ChannelKind::Lark,
                    label: "Team".into(),
                    app_id: "cli_1".into(),
                    secret: "shhh".into(),
                    route: "oc_1".into(),
                    route_label: "Team".into(),
                    preferred: true,
                    ..Default::default()
                }],
            };

            handle_request(
                &writer,
                &state,
                1,
                DaemonRequest::ChannelsPut { set: set.clone() },
            )
            .unwrap();
            assert!(matches!(answer(&mut client, 1), DaemonResponse::Ack));
            assert_eq!(ChannelSet::read(&state.paths.channels), set);
            let mode = fs::metadata(&state.paths.channels)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "an app secret must not be readable by others");

            handle_request(&writer, &state, 2, DaemonRequest::ChannelsGet).unwrap();
            match answer(&mut client, 2) {
                DaemonResponse::Channels { set, .. } => {
                    assert_eq!(set.revision, 4);
                    assert_eq!(set.bindings[0].route, "oc_1");
                    assert!(
                        set.bindings[0].secret.is_empty(),
                        "the answer says what is bound, never what it is bound with"
                    );
                }
                other => panic!("unexpected answer: {other:?}"),
            }

            // A controller that has fallen behind must not be able to take a
            // machine's channels away from it.
            handle_request(
                &writer,
                &state,
                3,
                DaemonRequest::ChannelsPut {
                    set: ChannelSet::default(),
                },
            )
            .unwrap();
            assert!(matches!(answer(&mut client, 3), DaemonResponse::Ack));
            assert_eq!(ChannelSet::read(&state.paths.channels), set);

            fs::remove_dir_all(&state.paths.root).ok();
        }

        /// An agent's MCP surface is its own process, so a receipt has nowhere
        /// to rest but here, and nothing to do with it but hand it to the one
        /// dashboard that reads the chat.
        #[test]
        fn a_receipt_waits_here_for_a_dashboard_and_is_handed_over_once() {
            use crate::channel::ChannelReceipt;

            let (mut client, server) = UnixStream::pair().unwrap();
            let state = test_state("receipts");
            let writer = Arc::new(Mutex::new(server));
            let answer = |client: &mut UnixStream, id: u64| loop {
                let frame = Frame::read_from(client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == id {
                    return frame.decode_json::<DaemonResponse>().unwrap();
                }
            };
            let receipt = ChannelReceipt {
                channel: "lark-1".into(),
                message_id: "om_1".into(),
                machine: String::new(),
                session_id: "a7f3c1".into(),
                label: "lexer".into(),
            };

            handle_request(
                &writer,
                &state,
                1,
                DaemonRequest::ChannelSent {
                    receipt: receipt.clone(),
                },
            )
            .unwrap();
            assert!(matches!(answer(&mut client, 1), DaemonResponse::Ack));

            handle_request(&writer, &state, 2, DaemonRequest::ChannelsGet).unwrap();
            match answer(&mut client, 2) {
                DaemonResponse::Channels { receipts, .. } => assert_eq!(receipts, vec![receipt]),
                other => panic!("unexpected answer: {other:?}"),
            }
            // Taken, not copied: a second dashboard asking must not be told
            // about a reply the first one is already holding.
            handle_request(&writer, &state, 3, DaemonRequest::ChannelsGet).unwrap();
            match answer(&mut client, 3) {
                DaemonResponse::Channels { receipts, .. } => assert!(receipts.is_empty()),
                other => panic!("unexpected answer: {other:?}"),
            }

            fs::remove_dir_all(&state.paths.root).ok();
        }

        /// What an attaching client is told about the scroll region has to be
        /// measured in the grid that client is about to draw on.
        ///
        /// A resize leaves the tracked region describing a grid that no longer
        /// exists. The daemon's own parser is clamped by the resize and keeps
        /// rendering correctly, which is what made this hard to see - the fault
        /// only shows up in front of a person, because the region travels to
        /// every attaching client in the preamble. A client that installs a
        /// region shorter than its grid has an agent walking down with `ESC[1B`
        /// clamp at the region's last row: every remaining row of its interface
        /// piles onto that one and everything below it stays blank.
        #[test]
        fn an_attach_is_not_handed_a_scroll_region_from_a_grid_that_is_gone() {
            let state = test_state("stale-region");
            let paths = state.paths.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-stale-region".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                120,
                40,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            // The agent pins a footer: rows 1..36 scroll, the last four are its
            // composer. Tracked, and handed to a client attaching at this size.
            session.record_output(b"\x1b[1;36r");
            assert_eq!(
                scroll_regions(&session.screen_snapshot()),
                ["1;36"],
                "the region is handed over while it still describes the grid"
            );

            // The pane grows. The region now describes forty rows of a grid
            // that has eighty, and nothing has re-stated it.
            session.resize(120, 80).unwrap();
            let snapshot = session.screen_snapshot();
            assert!(
                scroll_regions(&snapshot).is_empty(),
                "nothing at all is claimed about the region until the app says: {:?}",
                String::from_utf8_lossy(&snapshot)
            );

            // And once the agent states it again, at the size it now has, it
            // travels once more.
            session.record_output(b"\x1b[1;76r");
            assert_eq!(
                scroll_regions(&session.screen_snapshot()),
                ["1;76"],
                "the region the app set at this size is handed over"
            );

            session.stop().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn renaming_a_profile_updates_stopped_records_and_refuses_live_holders() {
            struct Home(Option<std::ffi::OsString>);
            impl Drop for Home {
                fn drop(&mut self) {
                    // SAFETY: the suite runs one test at a time.
                    unsafe {
                        match &self.0 {
                            Some(home) => std::env::set_var("HOME", home),
                            None => std::env::remove_var("HOME"),
                        }
                    }
                }
            }
            let state = test_state("agy-profile-rename");
            let paths = state.paths.clone();
            let home = paths.root.join("home");
            fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
            let _home = Home(std::env::var_os("HOME"));
            // SAFETY: the suite runs one test at a time.
            unsafe { std::env::set_var("HOME", &home) };

            let store = profile_store(&state).unwrap();
            store.create("oldname").unwrap();

            let session = launch_session(
                &state,
                "muxloomd-agy-ren-1".into(),
                "agy".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/sh".into(),
                vec!["-c".into(), "sleep 30".into()],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                Some("oldname".into()),
            )
            .expect("launch");

            // Live session holding `oldname` blocks renaming.
            assert_eq!(
                live_profile_holder(&state, "oldname").as_deref(),
                Some("muxloomd-agy-ren-1")
            );

            // Once archived, renaming `oldname` -> `newname` succeeds and updates
            // the stopped record so a subsequent revival with profile=None reopens
            // in `newname`.
            let pid = session.snapshot().pid;
            archive_one(&state, "muxloomd-agy-ren-1").unwrap();
            if let Some(pid) = pid {
                wait_for_exit(pid, Duration::from_secs(5));
            }
            assert_eq!(live_profile_holder(&state, "oldname"), None);
            store.rename("oldname", "newname").unwrap();
            rename_profile_on_stopped_records(&state, "oldname", "newname");

            assert_eq!(session.snapshot().profile.as_deref(), Some("newname"));
            let revived = launch_session(
                &state,
                "muxloomd-agy-ren-1".into(),
                "agy".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/sh".into(),
                vec!["-c".into(), "sleep 30".into()],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .expect("revive in renamed profile");
            assert_eq!(revived.snapshot().profile.as_deref(), Some("newname"));

            revived.stop().unwrap();
            discard_root(paths.root);
        }

        /// An Agy session started in a profile runs with that profile's home,
        /// finds there the conversation it was told to reopen even though it
        /// was last written in the user's own home, keeps the profile on its
        /// record, and a revival that names no profile comes back in it.
        #[test]
        fn an_agy_session_runs_in_its_profile_with_its_conversation() {
            struct Home(Option<std::ffi::OsString>);
            impl Drop for Home {
                fn drop(&mut self) {
                    // SAFETY: the suite runs one test at a time.
                    unsafe {
                        match &self.0 {
                            Some(home) => std::env::set_var("HOME", home),
                            None => std::env::remove_var("HOME"),
                        }
                    }
                }
            }
            let state = test_state("agy-profile");
            let paths = state.paths.clone();
            let home = paths.root.join("home");
            let data = home.join(".gemini/antigravity-cli");
            fs::create_dir_all(data.join("conversations")).unwrap();
            fs::create_dir_all(data.join("brain/conv-1/.system_generated/logs")).unwrap();
            fs::write(data.join("conversations/conv-1.db"), "store").unwrap();
            fs::write(
                data.join("brain/conv-1/.system_generated/logs/transcript.jsonl"),
                "{}\n",
            )
            .unwrap();
            fs::write(
                data.join("history.jsonl"),
                "{\"display\":\"hi\",\"conversationId\":\"conv-1\",\"workspace\":\"/tmp\"}\n",
            )
            .unwrap();
            let _home = Home(std::env::var_os("HOME"));
            // SAFETY: the suite runs one test at a time, and the guard above
            // puts the value back.
            unsafe { std::env::set_var("HOME", &home) };
            let store = profile_store(&state).unwrap();
            let profile_home = store.create("work").unwrap();

            let seen = paths.root.join("seen-home");
            let id = "muxloomd-agy-profile";
            let launch = |profile: Option<String>| {
                launch_session(
                    &state,
                    id.into(),
                    "agy".into(),
                    "/tmp".into(),
                    String::new(),
                    false,
                    "/bin/sh".into(),
                    vec![
                        "-c".into(),
                        format!("printf %s \"$HOME\" > '{}'; sleep 30", seen.display()),
                        "--resume".into(),
                        "conv-1".into(),
                    ],
                    vec![],
                    1,
                    80,
                    24,
                    None,
                    None,
                    None,
                    profile,
                )
                .expect("launch")
            };
            let wait_for_home = || {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if let Ok(text) = fs::read_to_string(&seen)
                        && !text.is_empty()
                    {
                        return text;
                    }
                    assert!(Instant::now() < deadline, "the session never said its HOME");
                    thread::sleep(Duration::from_millis(20));
                }
            };

            let session = launch(Some("work".into()));
            assert_eq!(wait_for_home(), profile_home.to_string_lossy());
            assert_eq!(session.snapshot().profile.as_deref(), Some("work"));
            let copied = profile_home.join(".gemini/antigravity-cli");
            assert_eq!(
                fs::read_to_string(copied.join("conversations/conv-1.db")).unwrap(),
                "store"
            );
            assert!(copied.join("history.jsonl").is_file());
            // A profile in use cannot be deleted out from under its session.
            assert_eq!(live_profile_holder(&state, "work").as_deref(), Some(id));

            // Put down alone and brought back with no profile named: the record
            // remembers where it ran.
            let pid = session.snapshot().pid;
            archive_one(&state, id).unwrap();
            if let Some(pid) = pid {
                wait_for_exit(pid, Duration::from_secs(5));
            }
            let _ = fs::remove_file(&seen);
            let revived = launch(None);
            assert_eq!(wait_for_home(), profile_home.to_string_lossy());
            assert_eq!(revived.snapshot().profile.as_deref(), Some("work"));

            // And named back to the user's own home, it runs there.
            let pid = revived.snapshot().pid;
            archive_one(&state, id).unwrap();
            if let Some(pid) = pid {
                wait_for_exit(pid, Duration::from_secs(5));
            }
            let _ = fs::remove_file(&seen);
            let home_again = launch(Some("default".into()));
            assert_eq!(home_again.snapshot().profile, None);
            home_again.stop().unwrap();
            discard_root(paths.root);
        }

        /// Top-level `auto` launches pick the highest-quota signed-in profile,
        /// while subagents (direct children and grandchildren through non-Agy
        /// intermediaries) always inherit their main Agy ancestor's resolved
        /// profile even when the machine default is `auto`.
        #[test]
        fn auto_load_balances_top_level_and_subagents_strictly_inherit_parent_profile() {
            struct Home(Option<std::ffi::OsString>);
            impl Drop for Home {
                fn drop(&mut self) {
                    // SAFETY: the suite runs one test at a time.
                    unsafe {
                        match &self.0 {
                            Some(home) => std::env::set_var("HOME", home),
                            None => std::env::remove_var("HOME"),
                        }
                    }
                }
            }
            let state = test_state("agy-auto-inherit");
            let paths = state.paths.clone();
            let home = paths.root.join("home");
            let data = home.join(".gemini/antigravity-cli");
            fs::create_dir_all(&data).unwrap();
            fs::write(
                data.join("antigravity-oauth-token-unified"),
                "token-default",
            )
            .unwrap();
            let _home = Home(std::env::var_os("HOME"));
            // SAFETY: the suite runs one test at a time, and the guard restores HOME.
            unsafe { std::env::set_var("HOME", &home) };

            let store = profile_store(&state).unwrap();
            let work_home = store.create("work").unwrap();
            fs::write(
                work_home.join(".gemini/antigravity-cli/antigravity-oauth-token-unified"),
                "token-work",
            )
            .unwrap();

            // Seed cached quota: `work` has 95%, `default` has 30%.
            let mut usage_map = HashMap::new();
            usage_map.insert(
                "default".to_string(),
                crate::profiles::ProfileUsage {
                    gemini_5h_pct: Some(30),
                    gemini_weekly_pct: Some(50),
                    third_party_5h_pct: Some(100),
                    third_party_weekly_pct: Some(100),
                    updated_at: u64::MAX / 2,
                    ..crate::profiles::ProfileUsage::default()
                },
            );
            usage_map.insert(
                "work".to_string(),
                crate::profiles::ProfileUsage {
                    gemini_5h_pct: Some(95),
                    gemini_weekly_pct: Some(95),
                    third_party_5h_pct: Some(100),
                    third_party_weekly_pct: Some(100),
                    updated_at: u64::MAX / 2,
                    ..crate::profiles::ProfileUsage::default()
                },
            );
            store.save_usage_cache(&usage_map);
            store
                .set_active(Some(crate::profiles::AUTO_PROFILE))
                .unwrap();

            let spawn = |id: &str,
                         kind: &str,
                         parent: Option<&str>,
                         profile: Option<&str>,
                         out_file: &Path| {
                launch_session(
                    &state,
                    id.into(),
                    kind.into(),
                    "/tmp".into(),
                    String::new(),
                    false,
                    "/bin/sh".into(),
                    vec![
                        "-c".into(),
                        format!(
                            "printf %s \"$MUXLOOM_PROFILE\" > '{}'; sleep 30",
                            out_file.display()
                        ),
                    ],
                    vec![],
                    1,
                    80,
                    24,
                    parent.map(str::to_string),
                    None,
                    None,
                    profile.map(str::to_string),
                )
                .expect("launch")
            };
            let wait_file = |file: &Path| {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if let Ok(text) = fs::read_to_string(file)
                        && !text.is_empty()
                    {
                        return text;
                    }
                    assert!(Instant::now() < deadline, "never wrote {}", file.display());
                    thread::sleep(Duration::from_millis(20));
                }
            };

            // 1. Top-level Agy with profile=None follows machine active=auto ->
            //    `profile_auto == true` and picks `work` (95%).
            let f_top = paths.root.join("env-top");
            let top_auto = spawn("muxloomd-agy-top-auto", "agy", None, None, &f_top);
            assert_eq!(top_auto.snapshot().profile.as_deref(), Some("work"));
            assert!(top_auto.snapshot().profile_auto);
            assert_eq!(wait_file(&f_top), "work");

            // 2. Main Agy explicitly pinned to `default` (`profile_auto == false`):
            //    its direct subagent MUST strictly inherit `default` (`profile_auto == false`),
            //    even though machine active is `auto` and `work` has much higher quota.
            let f_main_def = paths.root.join("env-main-def");
            let main_def = spawn(
                "muxloomd-agy-main-def",
                "agy",
                None,
                Some("default"),
                &f_main_def,
            );
            assert_eq!(main_def.snapshot().profile, None);
            assert!(!main_def.snapshot().profile_auto);
            assert_eq!(wait_file(&f_main_def), "default");

            let f_child_def = paths.root.join("env-child-def");
            let child_def = spawn(
                "muxloomd-agy-child-def",
                "agy",
                Some("muxloomd-agy-main-def"),
                None,
                &f_child_def,
            );
            assert_eq!(
                child_def.snapshot().profile,
                None,
                "subagent of a pinned main agent must inherit parent's concrete profile"
            );
            assert!(!child_def.snapshot().profile_auto);
            assert_eq!(wait_file(&f_child_def), "default");

            // 3. Direct subagent AND grandchild across a non-Agy intermediate of
            //    an `auto`-mode main agent (`top_auto`) ARE ALSO `auto`:
            //    when quota flips (`default` = 100%, `work` = 10%), both direct
            //    subagents and `Agy(auto) -> Terminal -> Agy` grandchildren
            //    inherit `profile_auto == true` and load-balance onto `default`!
            let f_mid = paths.root.join("env-mid");
            let mid = spawn(
                "muxloomd-term-mid",
                "terminal",
                Some("muxloomd-agy-top-auto"),
                None,
                &f_mid,
            );
            assert_eq!(wait_file(&f_mid), "work");

            usage_map.get_mut("default").unwrap().gemini_5h_pct = Some(100);
            usage_map.get_mut("default").unwrap().gemini_weekly_pct = Some(100);
            usage_map.get_mut("work").unwrap().gemini_5h_pct = Some(10);
            store.save_usage_cache(&usage_map);

            let f_auto_child = paths.root.join("env-auto-child");
            let auto_child = spawn(
                "muxloomd-agy-auto-child",
                "agy",
                Some("muxloomd-agy-top-auto"),
                None,
                &f_auto_child,
            );
            assert!(
                auto_child.snapshot().profile_auto,
                "direct subagent of auto main agent must also be auto"
            );
            assert_eq!(
                auto_child.snapshot().profile,
                None,
                "auto subagent must load-balance onto highest-quota profile `default`"
            );
            assert_eq!(wait_file(&f_auto_child), "default");

            let f_grand = paths.root.join("env-grand");
            let grand = spawn(
                "muxloomd-agy-grand",
                "agy",
                Some("muxloomd-term-mid"),
                None,
                &f_grand,
            );
            assert!(
                grand.snapshot().profile_auto,
                "grandchild Agy across non-Agy intermediate of auto main agent must also be auto"
            );
            assert_eq!(
                grand.snapshot().profile,
                None,
                "grandchild Agy of auto main agent must load-balance onto `default`"
            );
            assert_eq!(wait_file(&f_grand), "default");

            grand.stop().unwrap();
            auto_child.stop().unwrap();
            mid.stop().unwrap();
            child_def.stop().unwrap();
            main_def.stop().unwrap();
            top_auto.stop().unwrap();
            discard_root(paths.root);
        }

        /// Daemon refuses switching a subagent away from its live Agy main
        /// agent, allows moving the subagent once its main agent has moved, and
        /// brings archived subagents back into their live main agent's current
        /// profile automatically.
        #[test]
        fn daemon_blocks_standalone_subagent_switch_and_follows_root_switch() {
            struct Home(Option<std::ffi::OsString>);
            impl Drop for Home {
                fn drop(&mut self) {
                    // SAFETY: the suite runs one test at a time.
                    unsafe {
                        match &self.0 {
                            Some(home) => std::env::set_var("HOME", home),
                            None => std::env::remove_var("HOME"),
                        }
                    }
                }
            }
            let state = test_state("agy-subtree-switch");
            let paths = state.paths.clone();
            let home = paths.root.join("home");
            fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
            let _home = Home(std::env::var_os("HOME"));
            // SAFETY: the suite runs one test at a time, and the guard restores HOME.
            unsafe { std::env::set_var("HOME", &home) };

            let store = profile_store(&state).unwrap();
            let _work_home = store.create("work").unwrap();

            let spawn = |id: &str, parent: Option<&str>, profile: Option<&str>| {
                launch_session(
                    &state,
                    id.into(),
                    "agy".into(),
                    "/tmp".into(),
                    String::new(),
                    false,
                    "/bin/sh".into(),
                    vec!["-c".into(), "sleep 30".into()],
                    vec![],
                    1,
                    80,
                    24,
                    parent.map(str::to_string),
                    None,
                    None,
                    profile.map(str::to_string),
                )
            };

            let root = spawn("muxloomd-agy-main", None, Some("default")).unwrap();
            let child = spawn("muxloomd-agy-sub1", Some("muxloomd-agy-main"), None).unwrap();
            assert_eq!(root.snapshot().profile, None);
            assert_eq!(child.snapshot().profile, None);

            // Archive child alone and attempt to switch it to `work` while `main` is still live in `default`:
            // daemon must refuse.
            let cpid = child.snapshot().pid;
            archive_one(&state, "muxloomd-agy-sub1").unwrap();
            if let Some(pid) = cpid {
                wait_for_exit(pid, Duration::from_secs(5));
            }
            let err = spawn("muxloomd-agy-sub1", Some("muxloomd-agy-main"), Some("work"))
                .err()
                .expect("standalone subagent switch must be refused");
            assert!(
                err.to_string().contains("switch the main agent instead"),
                "{err:#}"
            );

            // Now move `main` to `work` first.
            let rpid = root.snapshot().pid;
            archive_one(&state, "muxloomd-agy-main").unwrap();
            if let Some(pid) = rpid {
                wait_for_exit(pid, Duration::from_secs(5));
            }
            let root_work = spawn("muxloomd-agy-main", None, Some("work")).unwrap();
            assert_eq!(root_work.snapshot().profile.as_deref(), Some("work"));

            // Now reviving `sub1` with `profile: None` automatically follows `main` into `work`,
            // and reviving with `profile: Some("work")` is allowed too.
            let child_work = spawn("muxloomd-agy-sub1", Some("muxloomd-agy-main"), None).unwrap();
            assert_eq!(
                child_work.snapshot().profile.as_deref(),
                Some("work"),
                "revived subagent must follow its live main agent's new profile"
            );

            child_work.stop().unwrap();
            root_work.stop().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn drained_main_agy_agent_switches_profile_and_continues_only_on_automatic_stop() {
            struct Home(Option<std::ffi::OsString>);
            impl Drop for Home {
                fn drop(&mut self) {
                    unsafe {
                        match self.0.take() {
                            Some(value) => std::env::set_var("HOME", value),
                            None => std::env::remove_var("HOME"),
                        }
                    }
                }
            }
            let state = test_state("agy-drain-failover");
            let paths = state.paths.clone();
            let home = paths.root.join("home");
            let default_auth = home.join(".gemini/antigravity-cli");
            fs::create_dir_all(&default_auth).unwrap();
            fs::write(
                default_auth.join("antigravity-oauth-token-unified"),
                "token-default",
            )
            .unwrap();
            let _home = Home(std::env::var_os("HOME"));
            // SAFETY: the suite runs one test at a time, and the guard restores HOME.
            unsafe { std::env::set_var("HOME", &home) };

            let store = profile_store(&state).unwrap();

            // Sign in `default` and `work`.
            let default_home = store.home(None).unwrap();
            let work_home = store.create("work").unwrap();
            fs::write(
                work_home.join(".gemini/antigravity-cli/antigravity-oauth-token-unified"),
                "token-work",
            )
            .unwrap();

            // Seed conversation `conv-drain-1` in `default` so `bring_conversation`
            // copies it over to `work` during automatic failover.
            let conv_id = "conv-drain-1";
            let default_conv_dir = default_home
                .join(".gemini/antigravity-cli/brain")
                .join(conv_id)
                .join(".system_generated/logs");
            fs::create_dir_all(&default_conv_dir).unwrap();
            fs::write(
                default_conv_dir.join("transcript.jsonl"),
                "{\"role\":\"user\",\"content\":\"implement stage 4\"}\n",
            )
            .unwrap();

            let workdir = paths.root.join("project");
            fs::create_dir_all(&workdir).unwrap();
            let log_file = paths.root.join("received.log");
            let fake_agy = paths.root.join("fake-agy.sh");
            let rule = "─".repeat(60);
            fs::write(
                &fake_agy,
                format!(
                    "#!/bin/sh\n\
                     trap '' INT\n\
                     stty -echo 2>/dev/null || true\n\
                     printf 'LAUNCH profile=%s auto=%s args=%s\\n' \"$MUXLOOM_PROFILE\" \"$MUXLOOM_PROFILE_AUTO\" \"$*\" >> '{}'\n\
                     printf '\\033[2J\\033[H{rule}\\r\\n> \\r\\n{rule}\\r\\n? for shortcuts\\r\\n'\n\
                     while IFS= read -r line; do\n\
                       clean=$(printf '%s' \"$line\" | tr -d '\\r\\033' | sed 's/\\[200~//g;s/\\[201~//g')\n\
                       printf 'INPUT profile=%s line=%s\\n' \"$MUXLOOM_PROFILE\" \"$clean\" >> '{}'\n\
                     done\n",
                    log_file.display(),
                    log_file.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

            // 1. False-positive guard: when `default` still has 80% quota, printing
            //    "You have exhausted your quota" must NOT trigger failover.
            let mut usage_map = HashMap::new();
            usage_map.insert(
                "default".to_string(),
                crate::profiles::ProfileUsage {
                    gemini_5h_pct: Some(80),
                    gemini_weekly_pct: Some(90),
                    updated_at: 100,
                    ..Default::default()
                },
            );
            usage_map.insert(
                "work".to_string(),
                crate::profiles::ProfileUsage {
                    gemini_5h_pct: Some(85),
                    gemini_weekly_pct: Some(95),
                    updated_at: 100,
                    ..Default::default()
                },
            );
            store.save_usage_cache(&usage_map);
            store.set_active(Some("auto")).unwrap();

            let session_id = "muxloomd-agy-1000-1-0";
            let root = launch_session(
                &state,
                session_id.into(),
                "agy".into(),
                workdir.to_string_lossy().into_owned(),
                "main-agent".into(),
                false,
                fake_agy.to_string_lossy().into_owned(),
                vec![
                    "--mode".into(),
                    "auto".into(),
                    "--resume".into(),
                    conv_id.into(),
                ],
                vec![],
                1000,
                80,
                24,
                None,
                None,
                Some("implement stage 4".into()),
                Some("default".into()),
            )
            .expect("launch root on default");
            // Enable auto mode on the session so we also verify `profile_auto` survives failover!
            root.metadata
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .profile_auto = true;

            // Wait until the initial fake-agy draws its live composer.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !root.live_composer_ready.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "initial fake-agy never drew composer"
                );
                thread::sleep(Duration::from_millis(20));
            }

            // Simulate a submitted prompt and an output screen showing quota drain while
            // `default` still reports 80% remaining quota -> must NOT switch!
            root.write_input(b"first task\r").unwrap();
            let drain_frame = format!(
                "\x1b[2J\x1b[HYou have exhausted your quota on this model.\r\n{rule}\r\n> \r\n{rule}\r\n? for shortcuts\r\n"
            );
            root.record_output_at(drain_frame.as_bytes(), now_ms().saturating_sub(3_000));
            check_and_failover_drained_agy_sessions(&state, 0, 0);
            assert_eq!(
                daemon_session(&state, session_id)
                    .unwrap()
                    .snapshot()
                    .profile,
                None,
                "healthy 80% quota must veto false-positive screen drain text"
            );

            // Now update `default` quota to 0% so it is genuinely drained.
            usage_map.get_mut("default").unwrap().gemini_5h_pct = Some(0);
            store.save_usage_cache(&usage_map);

            // 2. Manual-stop guard: user sends Esc (`\x1b`) after submitting -> MUST NOT switch!
            root.write_input(b"second task\r").unwrap();
            root.write_input(b"\x1b").unwrap();
            root.record_output_at(drain_frame.as_bytes(), now_ms().saturating_sub(3_000));
            check_and_failover_drained_agy_sessions(&state, 0, 0);
            assert_eq!(
                daemon_session(&state, session_id)
                    .unwrap()
                    .snapshot()
                    .profile,
                None,
                "manual Esc stop must NEVER trigger automatic profile switch"
            );

            // Also verify Ctrl+C (`\x03`) manual stop never switches!
            root.write_input(b"third task\r").unwrap();
            root.write_input(b"\x03").unwrap();
            root.record_output_at(drain_frame.as_bytes(), now_ms().saturating_sub(3_000));
            check_and_failover_drained_agy_sessions(&state, 0, 0);
            assert_eq!(
                daemon_session(&state, session_id)
                    .unwrap()
                    .snapshot()
                    .profile,
                None,
                "manual Ctrl+C stop must NEVER trigger automatic profile switch"
            );

            // 3. Automatic stop due to quota drain (no manual interrupt): MUST switch
            //    to `work`, copy `conv-drain-1`, preserve `profile_auto`, and submit `continue`!
            root.write_input(b"fourth task\r").unwrap();
            root.record_output_at(drain_frame.as_bytes(), now_ms().saturating_sub(3_000));
            check_and_failover_drained_agy_sessions(&state, 0, 0);

            let revived = daemon_session(&state, session_id).unwrap();
            let snap = revived.snapshot();
            assert_eq!(
                snap.profile.as_deref(),
                Some("work"),
                "drained main Agy session must switch onto healthy `work` profile"
            );
            assert!(
                snap.profile_auto,
                "auto load-balancing policy must be preserved across quota-drain failover"
            );
            assert!(
                work_home
                    .join(".gemini/antigravity-cli/brain")
                    .join(conv_id)
                    .join(".system_generated/logs/transcript.jsonl")
                    .is_file(),
                "conversation transcript must be copied into the new profile before resume"
            );

            // Wait for the revived `fake-agy.sh` to draw its live composer and receive `continue`!
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                drain_outbox(&state);
                let logged = fs::read_to_string(&log_file).unwrap_or_default();
                if logged.contains("INPUT profile=work line=continue") {
                    assert!(
                        logged.contains(
                            "LAUNCH profile=work auto=1 args=--mode auto --resume conv-drain-1"
                        ),
                        "revived launch must carry work profile, auto=1, and --resume: {logged}"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "revived session never received `continue`; log:\n{logged}"
                );
                thread::sleep(Duration::from_millis(30));
            }

            revived.stop().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn screen_snapshot_preserves_primary_screen_across_alt_attach() {
            let state = test_state("snapshot-primary-alt");
            let paths = state.paths.clone();
            let session = launch_session(
                &state,
                "muxloomd-agy-snapshot-primary-alt".into(),
                "agy".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                40,
                10,
                None,
                None,
                None,
                None,
            )
            .expect("launch");

            session.record_output(b"PRIMARY-SHELL-CONTENT\r\n");
            session.record_output(b"\x1b[?1049h\x1b[1;1HALT-SCREEN-VIEW");
            let alt_snapshot = session.screen_snapshot();
            let mut client = vt100::Parser::new(10, 40, 50);
            let mut client_inline = InlineScrollback::default();
            client_inline.process(&mut client, &alt_snapshot);
            assert!(client.screen().alternate_screen());
            assert!(client.screen().contents().contains("ALT-SCREEN-VIEW"));

            client_inline.process(&mut client, b"\x1b[?1049l");
            assert!(!client.screen().alternate_screen());
            assert!(
                client.screen().contents().contains("PRIMARY-SHELL-CONTENT"),
                "primary screen content must survive exiting alt after attaching on alt: {:?}",
                client.screen().contents()
            );

            session.stop().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn resync_offset_preserves_digit_prefixed_text_and_skips_utf8_continuations() {
            let state = test_state("resync-utf8-digits");
            let paths = state.paths.clone();
            fs::create_dir_all(&paths.root).unwrap();
            let path = paths.root.join("sample.ansi");
            let mut bytes = b"xxxx".to_vec();
            bytes.extend_from_slice("界".as_bytes());
            bytes.extend_from_slice(b"12px\nnext");
            fs::write(&path, &bytes).unwrap();
            let mut file = File::open(&path).unwrap();
            let end = bytes.len() as u64;

            let aligned = resync_offset(&mut file, 5, end).unwrap();
            let mut rest = String::new();
            file.seek(SeekFrom::Start(aligned)).unwrap();
            file.read_to_string(&mut rest).unwrap();
            assert!(
                rest.starts_with("12px") || rest.starts_with("next"),
                "must never land mid-UTF-8 or chop valid text: {rest:?}"
            );
            assert!(
                !rest.starts_with("px"),
                "plain text starting with digits must not be misread as a cut CSI: {rest:?}"
            );

            discard_root(paths.root);
        }

        #[test]
        fn handover_ask_age_ages_even_when_running_generation_is_empty() {
            let state = test_state("handover-empty-gen");
            let paths = state.paths.clone();
            fs::create_dir_all(&paths.root).unwrap();
            let past_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                - 10_000;
            fs::write(&paths.handover, format!("\t{past_ms}")).unwrap();

            let age = handover_ask_age(&paths).expect("pre-generation daemon should be outranked");
            assert!(
                age >= Duration::from_secs(9),
                "empty-generation handover ask must age instead of resetting to zero: {age:?}"
            );
            discard_root(paths.root);
        }

        #[test]
        fn daemon_process_alive_rejects_non_positive_pid() {
            let state = test_state("non-positive-pid");
            let paths = state.paths.clone();
            fs::create_dir_all(&paths.root).unwrap();
            for bad in ["0", "-1", "-42"] {
                fs::write(&paths.pid, bad).unwrap();
                assert!(
                    !daemon_process_alive(&paths),
                    "pid {bad} must never be treated as an alive daemon"
                );
            }
            discard_root(paths.root);
        }

        #[test]
        fn draining_daemon_does_not_discard_live_temporary_session_on_handover() {
            let state = test_state("drain-temp-handover");
            let paths = state.paths.clone();
            let scratch_dir = paths.scratch.join("muxloomd-codex-temporal-handover");
            fs::create_dir_all(&scratch_dir).unwrap();
            let session = launch_session(
                &state,
                "muxloomd-codex-temporal-handover".into(),
                "codex".into(),
                scratch_dir.to_string_lossy().into_owned(),
                String::new(),
                true,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .expect("launch temporary");
            let metadata_path = paths.sessions.join("muxloomd-codex-temporal-handover.json");
            let socket_path =
                keeper::socket_path_for(&paths.keepers, "muxloomd-codex-temporal-handover");
            assert!(metadata_path.is_file());
            assert!(scratch_dir.is_dir());

            state.draining.store(true, Ordering::Release);
            let (_adopted, status) =
                connect_keeper(&socket_path, Duration::from_secs(2)).expect("adopt keeper");
            assert!(status.alive);

            thread::sleep(Duration::from_millis(120));
            assert!(
                metadata_path.is_file(),
                "draining old daemon must not delete adopted temporary session metadata"
            );
            assert!(
                scratch_dir.is_dir(),
                "draining old daemon must not remove adopted temporary session scratch dir"
            );

            let _ = session.stop();
            discard_root(paths.root);
        }

        /// The parameters of every scroll region `bytes` installs.
        fn scroll_regions(bytes: &[u8]) -> Vec<String> {
            let mut regions = Vec::new();
            let mut rest = bytes;
            while let Some(start) = rest.windows(2).position(|pair| pair == b"\x1b[") {
                let body = &rest[start + 2..];
                let Some(end) = body.iter().position(|byte| (0x40..=0x7e).contains(byte)) else {
                    break;
                };
                let parameters = &body[..end];
                if body[end] == b'r'
                    && parameters
                        .iter()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b';'))
                {
                    regions.push(String::from_utf8_lossy(parameters).into_owned());
                }
                rest = &body[end + 1..];
            }
            regions
        }

        /// An agent that pins a footer under a scroll region — its composer
        /// and status lines held still while the transcript scrolls above
        /// them — is handed back to an attaching client exactly as it stands.
        ///
        /// The rows of a snapshot step from one to the next with a newline.
        /// Installed ahead of them, the region caught every one of those on its
        /// last row and scrolled instead of moving down: the transcript came
        /// out shifted up by the height of the footer, the footer itself was
        /// gone, and the rows that scrolled off landed in the client's history
        /// a second time.
        #[test]
        fn an_attach_keeps_a_pinned_footer_where_the_app_drew_it() {
            let state = test_state("pinned-footer");
            let paths = state.paths.clone();
            let session = launch_session(
                &state,
                "muxloomd-codex-pinned-footer".into(),
                "codex".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                40,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let mut drawn = Vec::new();
            for row in 1..=20 {
                drawn.extend_from_slice(format!("\x1b[{row};1Hturn {row}").as_bytes());
            }
            for row in 21..=24 {
                drawn.extend_from_slice(format!("\x1b[{row};1Hfooter {row}").as_bytes());
            }
            drawn.extend_from_slice(b"\x1b[1;20r\x1b[22;10H");
            session.record_output(&drawn);
            let (daemon_contents, daemon_cursor) = {
                let screen = session.screen.lock().unwrap();
                (
                    screen.screen().contents(),
                    screen.screen().cursor_position(),
                )
            };

            let mut client = vt100::Parser::new(24, 40, 1_000);
            let mut inline = InlineScrollback::default();
            inline.process(&mut client, &session.screen_snapshot());

            assert_eq!(
                client.screen().contents(),
                daemon_contents,
                "the client draws what the daemon holds, footer and all"
            );
            assert_eq!(client.screen().cursor_position(), daemon_cursor);
            client.set_scrollback(usize::MAX);
            assert_eq!(
                client.screen().scrollback(),
                0,
                "drawing a snapshot scrolls nothing into the client's history"
            );
            client.set_scrollback(0);
            // And the region is the app's again, so its next line of transcript
            // scrolls the turns and leaves the footer where it is.
            inline.process(&mut client, b"\x1b[20;1H\nturn 21");
            let contents = client.screen().contents();
            assert!(
                contents.starts_with("turn 2\n") && contents.contains("turn 21\nfooter 21"),
                "the region scrolls the transcript above the footer: {contents:?}"
            );

            session.stop().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn visible_pty_screen_drives_agent_working_state() {
            let state = test_state("visible-working");
            let session = launch_session(
                &state,
                "muxloomd-codex-visible-working".into(),
                "codex".into(),
                "/tmp".into(),
                "visible working state".into(),
                false,
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf '\\033]0;⠋ project\\007\\033[2J\\033[H• Working'; sleep 1".into(),
                ],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(1);
            while !session.snapshot().working && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert!(session.snapshot().working);
            session.archive().unwrap();
            let archived = session.snapshot();
            assert!(archived.archived && archived.dead);
            assert!(!archived.working);
            assert!(!archived.needs_attention);
            // When it was put down, which is what orders an archive. Recorded
            // once: a later look at the same record must not restamp it.
            let put_down = archived.archived_at.expect("archived_at is recorded");
            assert!(put_down >= archived.created_at);
            session.mark_dead();
            assert_eq!(session.snapshot().archived_at, Some(put_down));
        }

        /// A dialog as the daemon sees it: the title at rest, the cursor
        /// hidden by the dialog that took the keyboard, and the question drawn
        /// above its options for the reason to be read from.
        fn approval_screen(reason_word: &str) -> Vec<u8> {
            format!(
                "\x1b]0;project\x07\x1b[?25h\x1b[2J\x1b[H{reason_word} needed\n❯ 1. Yes\n  2. No\x1b[?25l"
            )
            .into_bytes()
        }

        /// A turn as the daemon sees it: a spinner in the title.
        fn working_screen() -> Vec<u8> {
            b"\x1b]0;\xe2\xa0\x8b project\x07\x1b[?25h\x1b[2J\x1b[H\xe2\x80\xa2 Working".to_vec()
        }

        /// A session at its prompt box: title at rest, cursor shown.
        fn idle_screen() -> Vec<u8> {
            b"\x1b]0;project\x07\x1b[?25h\x1b[2J\x1b[Hready when you are".to_vec()
        }

        /// Draw `bytes` as if they arrived just outside the paint window, so
        /// a test that draws several frames in a row is not read as a turn
        /// painting itself.
        fn draw(session: &ManagedSession, bytes: &[u8]) {
            session.record_output_at(bytes, now_ms() - crate::activity::PAINT_WINDOW_MS - 1);
        }

        /// A daemon an agent started inherits that agent's identity, and a
        /// keeper hands its environment on to the session: Claude Code then
        /// ran as a child of the agent that restarted the daemon and kept no
        /// transcript, and a person's session took a parent and limits it was
        /// never given. Whatever started the daemon, none of it gets through.
        #[test]
        fn a_keeper_does_not_inherit_the_session_that_started_the_daemon() {
            let mut command = Command::new("true");
            command.env("ANTHROPIC_BASE_URL", "https://proxy.example");
            scrub_inherited_session(&mut command);
            let removed: Vec<String> = command
                .get_envs()
                .filter(|(_, value)| value.is_none())
                .map(|(name, _)| name.to_string_lossy().into_owned())
                .collect();
            for name in [
                "CLAUDECODE",
                "CLAUDE_CODE_SESSION_ID",
                "CLAUDE_CODE_CHILD_SESSION",
                "CODEX_SANDBOX",
                "MUXLOOM_SESSION_ID",
                "MUXLOOM_SESSION_PARENT",
                "MUXLOOM_MAY_MESSAGE",
                "MUXLOOM_MAY_LAUNCH",
                "MUXLOOM_MAY_REACH_PERSON",
            ] {
                assert!(
                    removed.iter().any(|removed| removed == name),
                    "{name} is inherited"
                );
            }
            // What the person configured for themselves stays.
            assert!(
                command
                    .get_envs()
                    .any(|(name, value)| name == "ANTHROPIC_BASE_URL" && value.is_some())
            );
            // And a value the launch sets afresh wins over the removal.
            command.env("MUXLOOM_SESSION_ID", "muxloomd-claude-new");
            assert!(command.get_envs().any(|(name, value)| {
                name == "MUXLOOM_SESSION_ID"
                    && value.is_some_and(|value| value == "muxloomd-claude-new")
            }));
        }

        #[test]
        fn a_turn_is_read_off_the_title_and_the_paint_rate_and_a_dialog_off_the_cursor() {
            let state = test_state("freshness");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-codex-freshness".into(),
                "codex".into(),
                "/tmp".into(),
                "freshness".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // A spinner in the title is a turn running, however quiet the PTY:
            // a turn that shells out to a build says nothing for minutes.
            draw(&session, &working_screen());
            assert!(session.snapshot().working);
            session.record_output_at(
                &working_screen(),
                now_ms() - crate::activity::SPINNER_HELD_QUIET_MS + 60_000,
            );
            assert!(session.snapshot().working);
            // Quiet for long enough, though, and what is on screen is a frame
            // frozen by a turn that wedged.
            session.record_output_at(
                &working_screen(),
                now_ms() - crate::activity::SPINNER_HELD_QUIET_MS - 1,
            );
            assert!(!session.snapshot().working);

            // A runtime with no spinner in its title is stopped once it has
            // not painted for the length of the window, however many frames
            // it painted before that.
            draw(&session, &idle_screen());
            let quiet = now_ms() - crate::activity::PAINT_WINDOW_MS - 1;
            for _ in 0..8 {
                session.record_output_at(&[b'.'; 200], quiet);
            }
            let snapshot = session.snapshot();
            assert!(
                !snapshot.working && !snapshot.needs_attention,
                "{snapshot:?}"
            );

            // A dialog hides the cursor; the reason reads back as the
            // question the dialog draws above its options.
            draw(&session, &approval_screen("gpu quota approval"));
            let snapshot = session.snapshot();
            assert!(
                snapshot.needs_attention && !snapshot.working,
                "{snapshot:?}"
            );
            assert_eq!(
                snapshot.attention_reason.as_deref(),
                Some("gpu quota approval needed")
            );
            // The runtime's own notification, when it sends one, names the
            // question better than the screen does.
            session.record_output(b"\x1b]9;Approval requested: cargo publish\x07");
            assert_eq!(
                session.snapshot().attention_reason.as_deref(),
                Some("Approval requested: cargo publish")
            );
            // Answered: the box is back, and the cursor with it.
            draw(&session, &idle_screen());
            let snapshot = session.snapshot();
            assert!(
                !snapshot.needs_attention && !snapshot.working,
                "{snapshot:?}"
            );

            // And a turn is a turn while it paints — a dozen frames a second.
            for _ in 0..8 {
                session.record_output(&[b'.'; 200]);
            }
            assert!(session.snapshot().working);

            session.archive().unwrap();
            discard_root(root);
        }

        /// Launch a quiet `/bin/cat` child under a parent, for tests about
        /// what the child's screen means to the agent that started it.
        fn launch_child_with_parent(
            state: &Arc<DaemonState>,
            name: &str,
            parent: Option<&str>,
        ) -> Arc<ManagedSession> {
            launch_session(
                state,
                format!("muxloomd-codex-{name}"),
                "codex".into(),
                "/tmp".into(),
                name.into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                parent.map(str::to_string),
                None,
                None,
                None,
            )
            .unwrap()
        }

        /// A client that stopped reading is let go of, rather than taking the
        /// session down with it. The thread writing these frames is the thread
        /// draining the session's keeper, and behind the keeper is the PTY: a
        /// dashboard suspended mid-attach fills its socket, and with nothing to
        /// time the write out the agent ends up blocked on its own output.
        #[test]
        fn a_client_that_stopped_reading_is_let_go_of_rather_than_wedging_the_session() {
            let state = test_state("broadcast-wedge");
            let session = launch_child_with_parent(&state, "wedged", None);
            let (mut client, server) = UnixStream::pair().unwrap();
            // serve_client sets this on every connection; a short one here so
            // the test does not sit out the real window.
            server
                .set_write_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            // Held here as serve_client holds it: the connection carries this
            // client's other streams and its request answers too, so letting
            // the subscription go does not on its own close anything.
            let connection = Arc::new(Mutex::new(server));
            session
                .subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(
                    1,
                    Subscriber {
                        client_id: 1,
                        stream_id: 7,
                        writer: Arc::clone(&connection),
                        after_seq: 0,
                        columns: 80,
                        rows: 24,
                        last_active_ms: 0,
                    },
                );

            // Nobody ever reads `client`. Write until the socket will take no
            // more, which on a real link is a dashboard that stopped keeping up.
            let payload = vec![b'x'; DATA_CHUNK_SIZE];
            let started = Instant::now();
            let attached = || {
                !session
                    .subscribers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_empty()
            };
            for _ in 0..256 {
                if !attached() {
                    break;
                }
                session.broadcast(1, &payload);
            }
            assert!(
                !attached(),
                "a client taking nothing at all has to be let go of"
            );
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "broadcasting must not wait on a client indefinitely"
            );

            // And the connection went with it: everything else sharing that
            // socket would read the tail of the half-written frame as a header.
            client
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let mut sink = [0_u8; 64 * 1024];
            let closed = loop {
                match client.read(&mut sink) {
                    Ok(0) => break true,
                    Ok(_) => continue,
                    Err(_) => break false,
                }
            };
            assert!(closed, "a connection written half a frame has to be closed");
            drop(connection);
        }

        /// Rewind the current edge's last tell so the next reminder comes due
        /// without the test waiting real minutes for it.
        fn age_parent_alert(child: &ManagedSession, ms: u64) {
            if let Some(edge) = child
                .alert_edge
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_mut()
            {
                edge.last_claimed_at = edge.last_claimed_at.saturating_sub(ms);
            }
        }

        /// Read the child as free for long enough that what it is waiting on
        /// afterwards counts as a different question, without the test standing
        /// there for a minute. One pass says it stopped waiting; the rewind is
        /// the minute it then spent not waiting.
        fn settle_parent_alert(child: &ManagedSession) {
            let mut free = child.snapshot();
            free.needs_attention = false;
            free.attention_reason = None;
            child.note_parent_alert(&free);
            if let Some(edge) = child
                .alert_edge
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_mut()
            {
                edge.free_since = edge.free_since.saturating_sub(PARENT_ALERT_SETTLE_MS + 1);
            }
        }

        /// What the parent depends on: one tell per question, widening
        /// reminders (60s, 5min, 15min) while it sits unanswered, then silence
        /// until the question actually changes - so one stuck screen, least
        /// of all a wrongly-classified one, cannot become a minute-ticker.
        #[test]
        fn a_waiting_child_is_told_about_once_and_the_reminders_widen_to_silence() {
            let state = test_state("parent-edge");
            let root = state.paths.root.clone();
            let child = launch_child_with_parent(&state, "parent-edge", Some("the-parent"));
            let note = |child: &ManagedSession| {
                let snapshot = child.snapshot();
                child.note_parent_alert(&snapshot);
            };

            // An idle child with an idle screen says nothing to its parent.
            draw(&child, &idle_screen());
            note(&child);
            assert!(child.take_parent_alert().is_none());

            // A working one says less: the edge is the fall onto a question,
            // not the child being busy. The bullet and middle dot are spelled
            // as their UTF-8 bytes because byte strings take no \u escapes.
            draw(&child, &working_screen());
            assert!(child.snapshot().working);
            note(&child);
            assert!(child.take_parent_alert().is_none());

            // The moment it stops working and asks for approval, the first
            // tell is immediate, and it says who is waiting and why.
            draw(&child, &approval_screen("gpu quota approval"));
            note(&child);
            let alert = child.take_parent_alert().expect("the edge is handed over");
            assert_eq!(alert.session_id, "muxloomd-codex-parent-edge");
            assert_eq!(alert.parent_session_id, "the-parent");
            assert_eq!(alert.kind, "codex");
            assert_eq!(
                alert.attention_reason.as_deref(),
                Some("gpu quota approval needed")
            );

            // The same question afterwards: nothing in the same breath, the
            // first reminder at a minute, the second not before five.
            note(&child);
            assert!(child.take_parent_alert().is_none());
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[0] + 1);
            note(&child);
            assert!(child.take_parent_alert().is_some(), "first reminder at 60s");
            // The margins are minutes wide, not a millisecond: the test's own
            // clock has to fit inside the "not yet" one.
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[1] - 60_000);
            note(&child);
            assert!(
                child.take_parent_alert().is_none(),
                "the second reminder waits the full five minutes"
            );
            age_parent_alert(&child, 60_001);
            note(&child);
            assert!(child.take_parent_alert().is_some(), "second at 5min");
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[2] + 1);
            note(&child);
            assert!(child.take_parent_alert().is_some(), "third at 15min");

            // Ceiling: the first tell and three reminders is all the same
            // question ever gets. An hour later, still silence - and a
            // classifier blinking off and back onto the same question does
            // not hand the ticker back.
            age_parent_alert(&child, 3_600_000);
            note(&child);
            assert!(
                child.take_parent_alert().is_none(),
                "four tells is the leash"
            );
            let mut blink = child.snapshot();
            blink.needs_attention = false;
            child.note_parent_alert(&blink);
            age_parent_alert(&child, 3_600_000);
            note(&child);
            assert!(
                child.take_parent_alert().is_none(),
                "an attention flicker resets nothing"
            );

            // Silence means *until the child gets to a different question*,
            // and getting to one means having stopped waiting on the way. A key
            // changing under a child that has been waiting all along is the
            // reading changing: last words the child never had, and last words
            // that read differently while the same dialog sits there.
            let mut moved = child.snapshot();
            moved.recap = Some("waiting on the gpu quota".into());
            child.note_parent_alert(&moved);
            assert!(
                child.take_parent_alert().is_none(),
                "last words merely turning up are not a new question"
            );
            moved.recap = Some("but this line is new".into());
            child.note_parent_alert(&moved);
            assert!(
                child.take_parent_alert().is_none(),
                "nor are they, read differently, under a child that never moved"
            );

            // Free for a minute, and then the same words are a new question:
            // this is the door the schedule is meant to reopen, and the only
            // one.
            settle_parent_alert(&child);
            moved.recap = Some("and now it is asking something else".into());
            child.note_parent_alert(&moved);
            assert!(
                child.take_parent_alert().is_some(),
                "a new question after a settled stretch is told about at once"
            );
            settle_parent_alert(&child);
            draw(&child, &approval_screen("second opinion"));
            note(&child);
            let alert = child.take_parent_alert().expect("new reason is a new edge");
            assert_eq!(
                alert.attention_reason.as_deref(),
                Some("second opinion needed")
            );

            // A child nobody started is no one's errand: the same fall marks
            // nothing for no parent to hear about.
            let orphan = launch_child_with_parent(&state, "parent-edge-orphan", None);
            draw(&orphan, &approval_screen("gpu quota approval"));
            let snapshot = orphan.snapshot();
            assert!(snapshot.needs_attention);
            orphan.note_parent_alert(&snapshot);
            assert!(orphan.take_parent_alert().is_none());

            child.archive().unwrap();
            orphan.archive().unwrap();
            discard_root(root);
        }

        /// The leash holds through a *missing* reading, which is the way it
        /// actually gets tested. Last words are scraped, and scraping fails
        /// where the question does not: the runtime drops and retakes its
        /// transcript claim, a modal covers the last thing said. Counting
        /// either blink as a new question restarts the schedule at zero with
        /// the first tell due at once, and a child parked on one dialog for an
        /// afternoon becomes a nag a minute at its parent - the exact failure
        /// the widening reminders exist to prevent, arriving through the door
        /// marked "told about at once".
        #[test]
        fn last_words_going_missing_and_coming_back_is_not_a_new_question() {
            let state = test_state("parent-edge-blink");
            let root = state.paths.root.clone();
            let told = |child: &ManagedSession, recap: Option<&str>| {
                let mut snapshot = child.snapshot();
                snapshot.recap = recap.map(str::to_string);
                child.note_parent_alert(&snapshot);
                child.take_parent_alert().is_some()
            };

            // A question that arrives with its last words attached, and a
            // reading that then blinks out and back while nothing moves.
            let child = launch_child_with_parent(&state, "parent-edge-blink", Some("the-parent"));
            draw(&child, &approval_screen("gpu quota approval"));
            assert!(told(&child, Some("waiting on the gpu quota")), "first tell");
            assert!(!told(&child, None), "last words going missing is not news");
            assert!(
                !told(&child, Some("waiting on the gpu quota")),
                "nor is them coming back"
            );

            // And the blinking has not refilled the tank behind itself: the
            // reminders come due where they always would have, and the fourth
            // tell is still the last one.
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[0] + 1);
            assert!(told(&child, None), "first reminder, on the same schedule");
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[1] + 1);
            assert!(told(&child, Some("waiting on the gpu quota")), "second");
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[2] + 1);
            assert!(told(&child, None), "third");
            age_parent_alert(&child, 3_600_000);
            assert!(
                !told(&child, Some("waiting on the gpu quota")),
                "four tells is still the leash"
            );

            // The other direction: an edge installed while the reading was
            // missing learns it when it turns up - quietly, owing nothing for
            // the arrival - and that is what lets a real change afterwards be
            // measured against real last words instead of against a blank.
            let late = launch_child_with_parent(&state, "parent-edge-late", Some("the-parent"));
            draw(&late, &approval_screen("gpu quota approval"));
            assert!(told(&late, None), "the first tell, last words or not");
            assert!(
                !told(&late, Some("waiting on the gpu quota")),
                "the reading turning up is not a new question"
            );
            age_parent_alert(&late, PARENT_ALERT_REMINDERS_MS[0] + 1);
            assert!(told(&late, Some("waiting on the gpu quota")), "reminder");
            settle_parent_alert(&late);
            assert!(
                told(&late, Some("now waiting on a second opinion")),
                "a real change over a settled child is still told about at once"
            );

            child.archive().unwrap();
            late.archive().unwrap();
            discard_root(root);
        }

        /// The way this actually failed in the fleet, which the missing-reading
        /// test above does not cover: the last words are read out of the
        /// runtime's transcript when it has a claim on one and off the screen
        /// when it does not, and those two do not agree. A claim dropped and
        /// retaken swaps one answer for the other and back - both of them
        /// there, neither of them empty, the child never having moved off the
        /// permission dialog it has been parked on all afternoon.
        ///
        /// Counting each swap as a new question is a fresh schedule every time,
        /// each with its first tell due at once. One OpenCode session sitting
        /// on one dialog told its parent about itself fifty times in twelve
        /// hours that way, every message word for word the same as the last.
        #[test]
        fn last_words_changing_hands_between_their_two_sources_is_not_a_new_question() {
            let state = test_state("parent-edge-sources");
            let root = state.paths.root.clone();
            let told = |child: &ManagedSession, recap: &str| {
                let mut snapshot = child.snapshot();
                snapshot.recap = Some(recap.to_string());
                child.note_parent_alert(&snapshot);
                child.take_parent_alert().is_some()
            };
            // What the transcript says the session last said, and what can be
            // scraped off the same session's screen. Both are true; they are
            // answers to slightly different questions.
            let claimed = "let me inspect the environment first";
            let scraped = "$ venv/bin/pip list | grep -iE mlx";

            let child = launch_child_with_parent(&state, "parent-edge-sources", Some("the-parent"));
            draw(&child, &approval_screen("gpu quota approval"));
            assert!(told(&child, claimed), "first tell");
            assert!(
                !told(&child, scraped),
                "the claim dropping is not the child moving"
            );
            assert!(!told(&child, claimed), "nor is the claim coming back again");

            // Twelve hours of that, at the rate a dashboard and a room full of
            // MCP clients ask: the swap is the only thing happening, and the
            // schedule is the only thing that may speak.
            for _ in 0..64 {
                assert!(!told(&child, scraped));
                assert!(!told(&child, claimed));
            }
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[0] + 1);
            assert!(told(&child, scraped), "first reminder, at a minute");
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[1] + 1);
            assert!(told(&child, claimed), "second, at five");
            age_parent_alert(&child, PARENT_ALERT_REMINDERS_MS[2] + 1);
            assert!(told(&child, scraped), "third, at fifteen");
            age_parent_alert(&child, 86_400_000);
            for _ in 0..64 {
                assert!(!told(&child, claimed), "four tells is the whole leash");
                assert!(!told(&child, scraped), "four tells is the whole leash");
            }

            child.archive().unwrap();
            discard_root(root);
        }

        /// Weighing whether one agent may write into another is a question
        /// about parent links, and it is asked before every message and every
        /// keystroke one sends the other. It used to be asked with
        /// `ListSessions`, which draws every screen on the machine and carries
        /// back every conversation it has ever held, to read two fields off
        /// each record and throw the rest away.
        ///
        /// The archive is in the answer on purpose: the chain from a live
        /// session up to the one that started it can pass through an ancestor
        /// that has since been put down, and a lineage missing that link reads
        /// as "somebody else's session" and refuses a message that is allowed.
        #[test]
        fn a_lineage_round_carries_the_parent_links_and_not_the_sessions() {
            let (mut client, server) = UnixStream::pair().unwrap();
            let writer = Arc::new(Mutex::new(server));
            let answer = |client: &mut UnixStream, id: u64| loop {
                let frame = Frame::read_from(client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == id {
                    return frame.decode_json::<DaemonResponse>().unwrap();
                }
            };

            // An ancestor that was put down before this daemon started, which
            // is the only way a record reaches the archive index rather than
            // being adopted.
            let filed = "muxloomd-terminal-lineage-filed";
            let staging = test_state("lineage-stage");
            let elder = launch_session(
                &staging,
                filed.into(),
                "terminal".into(),
                "/tmp".into(),
                "the elder".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                111,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            elder.archive().unwrap();
            let record = elder.snapshot();
            drop(elder);

            let state = test_state("lineage");
            persist_session_metadata(&state.paths.sessions.join(format!("{filed}.json")), &record)
                .unwrap();
            fs::write(state.paths.history.join(format!("{filed}.ansi")), b"").unwrap();
            let root = state.paths.root.clone();
            let state = Arc::new(DaemonState::new(state.paths.clone(), KeeperMode::InProcess));

            let child = launch_child_with_parent(&state, "lineage-child", Some(filed));
            let orphan = launch_child_with_parent(&state, "lineage-orphan", None);

            // A client too old to know the question falls back to the whole
            // list, and it decides which by this string: a daemon that answers
            // `Lineage` without saying so leaves every client paying the old
            // price forever.
            handle_request(
                &writer,
                &state,
                0,
                DaemonRequest::Hello {
                    client_version: env!("CARGO_PKG_VERSION").into(),
                    protocol_version: PROTOCOL_VERSION,
                    capabilities: Vec::new(),
                },
            )
            .unwrap();
            let DaemonResponse::Hello { capabilities, .. } = answer(&mut client, 0) else {
                panic!("a hello must answer with a hello");
            };
            assert!(
                capabilities.iter().any(|it| it == LINEAGE_CAPABILITY),
                "the daemon must say it can answer a lineage round: {capabilities:?}"
            );

            handle_request(&writer, &state, 1, DaemonRequest::Lineage).unwrap();
            let DaemonResponse::Parents { parents } = answer(&mut client, 1) else {
                panic!("a lineage round must answer with parents");
            };
            let parent_of = |id: &str| {
                parents
                    .iter()
                    .find(|(session, _)| session == id)
                    .unwrap_or_else(|| panic!("{id} is missing from the lineage: {parents:?}"))
                    .1
                    .clone()
            };
            assert_eq!(
                parent_of(&child.snapshot().id),
                Some(filed.to_string()),
                "a live session's link to the one that started it"
            );
            assert_eq!(
                parent_of(filed),
                None,
                "the archived ancestor is in the answer, or the chain through it breaks"
            );
            assert_eq!(parent_of(&orphan.snapshot().id), None);

            child.archive().unwrap();
            orphan.archive().unwrap();
            discard_root(staging.paths.root.clone());
            discard_root(root);
        }

        /// Searching the machine is one round, and it names the sessions it
        /// found for itself.
        ///
        /// Asking per session meant fetching the list first - which draws every
        /// live screen to answer - and then one round trip per capture, for
        /// hundreds of sessions that mostly do not hold the word. The names
        /// have to come back with the matches or the caller needs that list
        /// anyway and nothing is saved.
        #[test]
        fn a_history_search_round_asks_every_capture_at_once_and_names_what_it_found() {
            let (mut client, server) = UnixStream::pair().unwrap();
            let writer = Arc::new(Mutex::new(server));
            let answer = |client: &mut UnixStream, id: u64| loop {
                let frame = Frame::read_from(client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == id {
                    return frame.decode_json::<DaemonResponse>().unwrap();
                }
            };
            let append = |path: PathBuf, line: &str| {
                // Appended rather than written: a live session's keeper holds
                // the same file open, and truncating it under the keeper is not
                // what a capture growing looks like.
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .unwrap()
                    .write_all(line.as_bytes())
                    .unwrap();
            };

            // A session put down before this daemon started, which is the only
            // way a record reaches the archive index. The archive is most of
            // what a machine has ever held, so a search that skipped it would
            // answer about the last few hours only.
            let filed = "muxloomd-terminal-search-filed";
            let staging = test_state("search-all-stage");
            let elder = launch_session(
                &staging,
                filed.into(),
                "terminal".into(),
                "/tmp".into(),
                "the filed one".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                222,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            elder.archive().unwrap();
            let record = elder.snapshot();
            drop(elder);

            let state = test_state("search-all");
            persist_session_metadata(&state.paths.sessions.join(format!("{filed}.json")), &record)
                .unwrap();
            fs::write(
                state.paths.history.join(format!("{filed}.ansi")),
                b"an anchovy was filed here\n",
            )
            .unwrap();
            let root = state.paths.root.clone();
            let state = Arc::new(DaemonState::new(state.paths.clone(), KeeperMode::InProcess));

            let holder = launch_child_with_parent(&state, "search-holder", None);
            let quiet = launch_child_with_parent(&state, "search-quiet", None);
            append(
                state
                    .paths
                    .history
                    .join(format!("{}.ansi", holder.snapshot().id)),
                "an anchovy swam past\n",
            );
            append(
                state
                    .paths
                    .history
                    .join(format!("{}.ansi", quiet.snapshot().id)),
                "nothing of the sort\n",
            );

            // A temporary session leaves no transcript by design, so a capture
            // sitting at its name is not the machine's history and is not
            // searched. Written anyway, because the skip has to be the reason
            // it stays out of the answer.
            let fleeting = launch_session(
                &state,
                "muxloomd-codex-search-fleeting".into(),
                "codex".into(),
                "/tmp".into(),
                "the fleeting one".into(),
                true,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            append(
                state
                    .paths
                    .history
                    .join(format!("{}.ansi", fleeting.snapshot().id)),
                "an anchovy in passing\n",
            );

            // A client too old to know the question walks the sessions itself,
            // and it decides which by this string: a daemon that answers
            // without saying so leaves every client paying the old price.
            handle_request(
                &writer,
                &state,
                0,
                DaemonRequest::Hello {
                    client_version: env!("CARGO_PKG_VERSION").into(),
                    protocol_version: PROTOCOL_VERSION,
                    capabilities: Vec::new(),
                },
            )
            .unwrap();
            let DaemonResponse::Hello { capabilities, .. } = answer(&mut client, 0) else {
                panic!("a hello must answer with a hello");
            };
            assert!(
                capabilities
                    .iter()
                    .any(|it| it == HISTORY_SEARCH_CAPABILITY),
                "the daemon must say it can search every capture at once: {capabilities:?}"
            );
            // Likewise the resume picker: an unadvertised thread listing leaves
            // every dashboard grepping every transcript on the machine.
            assert!(
                capabilities.iter().any(|it| it == THREADS_CAPABILITY),
                "the daemon must say it lists a folder's conversations: {capabilities:?}"
            );

            handle_request(
                &writer,
                &state,
                1,
                DaemonRequest::SearchHistoryAll {
                    query: "anchovy".into(),
                    max_matches: 10,
                    deep: false,
                },
            )
            .unwrap();
            let DaemonResponse::HistorySearch {
                hits,
                searched,
                skipped,
            } = answer(&mut client, 1)
            else {
                panic!("a history search must answer with hits");
            };
            assert_eq!(
                (searched, skipped),
                (3, 0),
                "three captures kept between them, and a near search reaches all of \
                 them when they are this small"
            );
            let found: Vec<(String, String)> = hits
                .iter()
                .map(|hit| (hit.session_id.clone(), hit.label.clone()))
                .collect();
            assert_eq!(
                found,
                vec![
                    (holder.snapshot().id, "search-holder".into()),
                    (filed.into(), "the filed one".into()),
                ],
                "the live session then the archived one, each carrying its label"
            );
            assert_eq!(
                hits[1].matches.first().map(|item| item.text.as_str()),
                Some("an anchovy was filed here"),
                "the matching line comes back with the hit"
            );

            holder.archive().unwrap();
            quiet.archive().unwrap();
            // A temporary session is never filed, so it is stopped instead.
            fleeting.stop().unwrap();
            discard_root(staging.paths.root.clone());
            discard_root(root);
        }

        #[test]
        fn a_near_search_keeps_the_captures_written_last_and_counts_what_it_dropped() {
            let state = test_state("search-pool");
            let root = state.paths.root.clone();
            let capture = |name: &str, bytes: usize| {
                let path = state.paths.history.join(format!("{name}.ansi"));
                fs::write(&path, "x".repeat(bytes)).unwrap();
                // Far enough apart that no filesystem's timestamp resolution
                // can call two of these the same moment.
                thread::sleep(Duration::from_millis(10));
                (name.to_string(), name.to_string(), path)
            };
            // Written oldest first, and handed over in that order too, so that
            // keeping the right two proves the sort and not the input order.
            let mut captures = vec![
                capture("stale", 100),
                capture("older", 100),
                capture("newest", 100),
            ];

            let skipped = narrow_to_pool(&mut captures, 150);

            assert_eq!(
                captures
                    .iter()
                    .map(|(id, ..)| id.as_str())
                    .collect::<Vec<_>>(),
                vec!["newest", "older"],
                "newest written first, and only as far as the budget reaches"
            );
            assert_eq!(skipped, 1, "the capture left unread is counted, not hidden");

            // The newest is read even when it alone is over budget: a pool that
            // can come back empty is worse than one that reads too much.
            let mut lone = vec![capture("enormous", 100)];
            assert_eq!(narrow_to_pool(&mut lone, 1), 0);
            assert_eq!(lone.len(), 1, "the first capture is never the one skipped");

            discard_root(root);
        }

        /// The other half of one round: whoever lists the sessions runs the
        /// edge check, and the one `DrainAlerts` hands the marked edges over -
        /// then forgets them, the way receipts are handed over.
        #[test]
        fn a_controller_round_collects_the_waiting_children_it_asked_for_once() {
            let (mut client, server) = UnixStream::pair().unwrap();
            let state = test_state("drain-alerts");
            let writer = Arc::new(Mutex::new(server));
            let answer = |client: &mut UnixStream, id: u64| loop {
                let frame = Frame::read_from(client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == id {
                    return frame.decode_json::<DaemonResponse>().unwrap();
                }
            };
            let child = launch_child_with_parent(&state, "drain-alerts", Some("the-parent"));
            draw(&child, &approval_screen("gpu quota approval"));
            assert!(child.snapshot().needs_attention);

            // A ListSessions is what marks it - the dashboard's own poll does
            // not take it away from the controller that will deliver it.
            handle_request(
                &writer,
                &state,
                1,
                DaemonRequest::ListSessions {
                    live_only: true,
                    only: None,
                },
            )
            .unwrap();
            assert!(matches!(
                answer(&mut client, 1),
                DaemonResponse::Sessions { .. }
            ));
            assert!(child.alert_pending.load(Ordering::Relaxed));
            handle_request(
                &writer,
                &state,
                2,
                DaemonRequest::ListSessions {
                    live_only: true,
                    only: None,
                },
            )
            .unwrap();
            assert!(matches!(
                answer(&mut client, 2),
                DaemonResponse::Sessions { .. }
            ));

            handle_request(&writer, &state, 3, DaemonRequest::DrainAlerts).unwrap();
            match answer(&mut client, 3) {
                DaemonResponse::Alerts { alerts } => {
                    assert_eq!(alerts.len(), 1);
                    assert_eq!(alerts[0].session_id, "muxloomd-codex-drain-alerts");
                    assert_eq!(alerts[0].parent_session_id, "the-parent");
                }
                other => panic!("unexpected answer: {other:?}"),
            }
            // Handed over, so gone: the next ask hears nothing until the
            // reminder schedule marks the still-unanswered question again.
            handle_request(&writer, &state, 4, DaemonRequest::DrainAlerts).unwrap();
            match answer(&mut client, 4) {
                DaemonResponse::Alerts { alerts } => assert!(alerts.is_empty()),
                other => panic!("unexpected answer: {other:?}"),
            }

            child.archive().unwrap();
            fs::remove_dir_all(&state.paths.root).ok();
        }

        /// A session records when it was launched in seconds; a transcript
        /// stamps itself in milliseconds. Handed to the matching as they are,
        /// every launch looks like it happened decades before every
        /// conversation in the folder, and "the transcript that began nearest
        /// this launch" quietly becomes "the oldest transcript here" - a fresh
        /// agent listed under a name and a recap belonging to work somebody
        /// did last month.
        #[test]
        fn a_launch_is_matched_against_transcripts_on_a_transcripts_own_clock() {
            fn thread(id: &str, started_at: u64) -> crate::native_history::NativeThread {
                crate::native_history::NativeThread {
                    id: id.into(),
                    path: PathBuf::from(format!("/tmp/{id}.jsonl")),
                    cwd: "/work".into(),
                    started_at,
                    updated_at: started_at,
                    forked_from: None,
                    title: None,
                    last_message: None,
                    first_message: None,
                }
            }

            // The launch as a session records it, and the same instant as a
            // transcript would stamp it.
            let launched_seconds = 1_787_649_863;
            let launched_ms = 1_787_649_863_000;
            let facts = [NativeFacts {
                created_at: launched_at_ms(launched_seconds),
                ..NativeFacts::default()
            }];
            let threads = [
                // Started a moment after the launch: this session's own.
                thread("its-own", launched_ms + 1_200),
                thread("last-month", launched_ms - 30 * 86_400_000),
            ];
            assert_eq!(
                crate::native_history::assign_threads(&facts, &threads),
                [Some(0)]
            );
        }

        /// The runtime's own account of the turn is what the session is
        /// listed by, and it is read again only when it has been added to.
        #[test]
        fn a_session_takes_its_name_and_its_recap_from_the_transcript_it_writes() {
            let state = test_state("native-read");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-native-read".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            let transcript = root.join("thread-1.jsonl");
            fs::write(
                &transcript,
                concat!(
                    r#"{"type":"ai-title","aiTitle":"an older name"}"#,
                    "\n",
                    r#"{"type":"ai-title","aiTitle":"the pty reader"}"#,
                    "\n",
                    r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done, and the tests pass."}]}}"#,
                    "\n",
                ),
            )
            .unwrap();
            let written = crate::native_history::last_written(&transcript).unwrap();
            {
                let mut native = session
                    .native
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                native.claim = Some(NativeClaim {
                    id: "thread-1".into(),
                    path: transcript.clone(),
                    // Older than the file, so this round has something to read.
                    read_at: written.saturating_sub(1),
                    title: None,
                    recap: None,
                });
                native.scanned_at = written;
            }
            session.last_output.store(written, Ordering::Relaxed);

            assert!(!refresh_native_claim(AgentKind::Claude, &session));
            let snapshot = session.snapshot();
            assert_eq!(snapshot.title.as_deref(), Some("the pty reader"));
            assert_eq!(snapshot.recap.as_deref(), Some("Done, and the tests pass."));
            assert_eq!(snapshot.thread.as_deref(), Some("thread-1"));
            // Persisted with it, so a daemon that restarts goes on reading the
            // same conversation instead of matching it again from scratch.
            let stored: DaemonSession =
                serde_json::from_slice(&fs::read(&session.metadata_path).unwrap()).unwrap();
            assert_eq!(stored.thread.as_deref(), Some("thread-1"));
            assert_eq!(stored.title.as_deref(), Some("the pty reader"));

            // Nothing has been added to it, so nothing is read.
            fs::write(&transcript, "").unwrap();
            assert!(!refresh_native_claim(AgentKind::Claude, &session));
            assert_eq!(
                session.snapshot().title.as_deref(),
                Some("the pty reader"),
                "a transcript that has not grown is not read again"
            );

            session.archive().unwrap();
            discard_root(root);
        }

        /// The matching can only tell a claim from a guess if the facts it is
        /// handed carry what the session was asked to open with - the live
        /// recording of this generation, the persisted one after a restart.
        #[test]
        fn the_matching_is_told_what_the_session_was_asked() {
            let state = test_state("native-facts");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-native-facts".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            assert_eq!(
                session_facts(1, &session).first_prompt,
                None,
                "nothing has been heard yet"
            );
            *session
                .first_prompt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some("fix the render glitch in the pty reader".into());
            assert_eq!(
                session_facts(1, &session).first_prompt.as_deref(),
                Some("fix the render glitch in the pty reader"),
                "the live recording reaches the matching"
            );

            session.archive().unwrap();
            discard_root(root);
        }

        /// Every runtime but OpenCode is handed its prompt in its command
        /// line, so the daemon never hears that opening typed and used to have
        /// no account of it at all - and would then record whatever was said
        /// to the session days later as the words it opened with. Those words
        /// appear in no transcript, so the session could not show which
        /// conversation was its own, and could be barred from it outright by
        /// its own false opening. The caller wrote that command line and now
        /// says what was in it.
        #[test]
        fn a_prompt_that_travelled_in_the_command_line_is_still_the_opening() {
            let state = test_state("native-argv");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-native-argv".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                Some("survey the open arm datasets and write it up".into()),
                None,
            )
            .unwrap();

            assert_eq!(
                session_facts(1, &session).first_prompt.as_deref(),
                Some("survey the open arm datasets and write it up"),
                "the matching is told what the command line asked for"
            );
            // Persisted with the record, so the opening outlives the daemon
            // generation that was told it.
            let stored: DaemonSession =
                serde_json::from_slice(&fs::read(&session.metadata_path).unwrap()).unwrap();
            assert_eq!(
                stored.first_prompt.as_deref(),
                Some("survey the open arm datasets and write it up")
            );

            // And the sentence somebody relays it afterwards is theirs, not
            // the conversation's opening - which is the whole failure this
            // closes, because a relayed message contradicts the transcript
            // and costs the session the thread it is actually writing.
            session
                .write_input(b"[muxloom] Message from claude: how far have you got?\r")
                .unwrap();
            assert_eq!(
                session
                    .first_prompt
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_deref(),
                Some("survey the open arm datasets and write it up"),
                "a later message does not displace the opening"
            );

            session.archive().unwrap();
            discard_root(root);
        }

        /// A second launch into the same folder is a second conversation, not
        /// an echo of the first: the opening line is recorded once, from the
        /// first payload the session is ever given, and what a restart brings
        /// back is the recording - never a later payload dressed as it.
        #[test]
        fn the_first_thing_a_session_is_asked_is_recorded_once_and_kept() {
            let state = test_state("native-record");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-native-record".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            session
                .write_input(b"fix the render glitch in the pty reader\r")
                .unwrap();
            assert_eq!(
                session
                    .first_prompt
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_deref(),
                Some("fix the render glitch in the pty reader"),
                "the opening is heard and kept"
            );
            // Persisted, so the next daemon generation matches against the
            // same opening the first one heard.
            let stored: DaemonSession =
                serde_json::from_slice(&fs::read(&session.metadata_path).unwrap()).unwrap();
            assert_eq!(
                stored.first_prompt.as_deref(),
                Some("fix the render glitch in the pty reader")
            );

            session
                .write_input(b"and now a second, quite different sentence\r")
                .unwrap();
            assert_eq!(
                session
                    .first_prompt
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_deref(),
                Some("fix the render glitch in the pty reader"),
                "the second payload is somebody else's sentence"
            );

            // A session whose real opening was a keystroke burst too small to
            // be a sentence keeps its opening unknown: the next substantial
            // payload came after the conversation started and must not be
            // recorded in its place.
            let burst = launch_session(
                &state,
                "muxloomd-claude-native-burst".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            burst.write_input(b"hi\r").unwrap();
            burst
                .write_input(b"a longer payload, arriving only second\r")
                .unwrap();
            assert_eq!(
                burst
                    .first_prompt
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_deref(),
                None,
                "a missed opening is not invented from a later input"
            );

            session.archive().unwrap();
            burst.archive().unwrap();
            fs::remove_dir_all(root).ok();
        }

        /// What the agent list orders by is when something was last submitted
        /// to a session — not a keystroke that sends nothing — and it is on
        /// the record, so the next daemon generation keeps the order.
        #[test]
        fn a_submission_marks_a_session_used_and_the_record_keeps_it() {
            let state = test_state("used-at");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-used-at".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let launched = session.snapshot().used_at.expect("a launch is a use");
            let stored = |session: &ManagedSession| -> DaemonSession {
                serde_json::from_slice(&fs::read(&session.metadata_path).unwrap()).unwrap()
            };
            assert_eq!(stored(&session).used_at, Some(launched));

            // Forget the launch, as a record from before this was kept would.
            session
                .metadata
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .used_at = None;
            session.write_input(b"half a word").unwrap();
            assert_eq!(session.snapshot().used_at, None, "nothing was sent");
            session.write_input(b"go\r").unwrap();
            let used = session.snapshot().used_at.expect("a submission is a use");
            assert!(used >= launched);
            assert_eq!(stored(&session).used_at, Some(used), "written through");

            session.archive().unwrap();
            fs::remove_dir_all(root).ok();
        }

        /// A claim taken on timing - which is how a crossed pair is made -
        /// asks for the folder to be looked through until the first words
        /// settle it, and stops asking once settled or out of budget.
        #[test]
        fn an_unweighed_claim_asks_for_the_folder_a_bounded_number_of_times() {
            let state = test_state("native-check");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-native-check".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            {
                let mut native = session
                    .native
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                native.claim = Some(NativeClaim {
                    id: "maybe-mine".into(),
                    path: root.join("maybe-mine.jsonl"),
                    // Nothing new to read; only the check can ask for a look.
                    read_at: u64::MAX,
                    title: None,
                    recap: None,
                });
            }
            *session
                .first_prompt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some("fix the render glitch in the pty reader".into());
            session.last_output.store(now_ms(), Ordering::Relaxed);

            for _ in 0..NATIVE_CLAIM_CHECK_LOOKS {
                assert!(
                    refresh_native_claim(AgentKind::Claude, &session),
                    "an unchecked claim asks the folder once more"
                );
            }
            assert!(
                !refresh_native_claim(AgentKind::Claude, &session),
                "and stops asking once the budget is spent"
            );

            // A claim the first words have agreed with stops asking at once.
            {
                let mut native = session
                    .native
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                native.claim_checked = true;
            }
            assert!(!refresh_native_claim(AgentKind::Claude, &session));

            session.archive().unwrap();
            // The keeper may still be closing its history file; removing the
            // scratch root is best-effort, as elsewhere in these tests.
            fs::remove_dir_all(root).ok();
        }

        /// Put a file's modification time where a test needs it, so a
        /// transcript can be one that stopped growing a while ago.
        fn set_modified(path: &std::path::Path, epoch_ms: u64) {
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_millis(epoch_ms);
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(when))
                .unwrap();
        }

        /// A conversation cleared with `/clear` is closed where it stands and
        /// a new file begins. Nothing says so; the session simply goes on
        /// talking into a transcript that is not the one it was matched to.
        ///
        /// The telling part is what it takes to be sure of that, because an
        /// agent that is only thinking looks the same from the outside: it
        /// prints continuously and appends nothing.
        #[test]
        fn a_session_lets_go_of_a_transcript_it_has_talked_past() {
            let state = test_state("native-stale");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-native-stale".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            let transcript = root.join("thread-1.jsonl");
            fs::write(&transcript, "{}\n").unwrap();
            // The conversation was closed five minutes ago and the file has
            // not been touched since.
            let written = now_ms().saturating_sub(5 * 60_000);
            set_modified(&transcript, written);
            assert_eq!(
                crate::native_history::last_written(&transcript),
                Some(written)
            );
            {
                let mut native = session
                    .native
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                native.claim = Some(NativeClaim {
                    id: "thread-1".into(),
                    path: transcript.clone(),
                    read_at: written,
                    title: Some("the conversation before".into()),
                    recap: Some("what it said last".into()),
                });
                native.scanned_at = written;
            }

            // Thinking: nothing has been asked since the file last grew, and
            // the spinner has been printing the whole time.
            session.last_output.store(now_ms(), Ordering::Relaxed);
            assert!(
                !refresh_native_claim(AgentKind::Claude, &session),
                "a session that has only just spoken is still on its thread"
            );
            assert_eq!(
                session.snapshot().title.as_deref(),
                Some("the conversation before")
            );

            // Still thinking, and long enough that the answer is well past the
            // minute the transcript has been quiet for. This is the reading
            // that used to take a working session's name away from it.
            session
                .last_submission
                .store(written.saturating_sub(60_000), Ordering::Relaxed);
            session.last_output.store(now_ms(), Ordering::Relaxed);
            assert!(
                !refresh_native_claim(AgentKind::Claude, &session),
                "an agent that is thinking out loud has not gone anywhere"
            );
            assert_eq!(
                session.snapshot().title.as_deref(),
                Some("the conversation before")
            );

            // Keys pressed at it after the file stopped growing - an arrow,
            // an Escape - repaint the screen and ask for nothing. Quiet
            // since, and this is not a conversation that went anywhere.
            session
                .last_input
                .store(written.saturating_add(1_000), Ordering::Relaxed);
            session
                .last_output
                .store(now_ms().saturating_sub(2 * 60_000), Ordering::Relaxed);
            assert!(
                !refresh_native_claim(AgentKind::Claude, &session),
                "a keystroke that submits nothing has not moved the conversation"
            );
            assert_eq!(
                session.snapshot().title.as_deref(),
                Some("the conversation before")
            );

            // Asked something after the file stopped growing, answered, and
            // quiet since: the words went into a transcript that is not this
            // one.
            session
                .last_submission
                .store(written.saturating_add(1_000), Ordering::Relaxed);
            assert!(
                refresh_native_claim(AgentKind::Claude, &session),
                "the folder has to be looked through for wherever it went"
            );
            {
                let native = session
                    .native
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                assert!(native.claim.is_none());
                assert_eq!(native.abandoned, vec!["thread-1".to_string()]);
            }
            let snapshot = session.snapshot();
            assert_eq!(
                snapshot.title, None,
                "that name belonged to a conversation that is over"
            );
            assert_eq!(
                snapshot.thread.as_deref(),
                Some("thread-1"),
                "the thread stays until a new one is found: it is what a resume reopens"
            );

            session.archive().unwrap();
            discard_root(root);
        }

        /// A launch told to reopen a conversation names it on the record at
        /// once, and the name survives the session being put down before the
        /// transcript ever grew.
        #[test]
        fn a_launch_told_to_reopen_a_conversation_records_it_before_the_transcript_grows() {
            let state = test_state("seeded-thread");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-seeded-thread".into(),
                "claude".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec!["--resume".into(), "ses-reopened".into()],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                session.snapshot().thread.as_deref(),
                Some("ses-reopened"),
                "the conversation is known from the command line, not from a match"
            );
            // Written as a thread, it is not handed to the matcher as a claim:
            // a claim is locked in, and a runtime that forks on resume has to
            // be free to land on the fork.
            let facts = session_facts(1, &session);
            assert_eq!(facts.seed.as_deref(), Some("ses-reopened"));
            assert_eq!(facts.claimed, None);

            session.archive().unwrap();
            let stored: DaemonSession =
                serde_json::from_slice(&fs::read(&session.metadata_path).unwrap()).unwrap();
            assert!(stored.archived);
            assert_eq!(stored.thread.as_deref(), Some("ses-reopened"));
            discard_root(root);
        }

        #[test]
        fn codex_title_spinner_survives_partial_visible_redraws() {
            let state = test_state("title-working");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-codex-title-working".into(),
                "codex".into(),
                "/tmp".into(),
                "title working state".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            session.record_output("\x1b]0;⠋ project\x07\x1b[2J\x1b[HWork".as_bytes());
            assert!(session.snapshot().working);
            session.record_output(b"\x1b[2K\r");
            assert!(
                session.snapshot().working,
                "erasing the visible status must not erase the title signal"
            );
            session.record_output(b"\x1b]0;project\x07");
            assert!(!session.snapshot().working);

            session.archive().unwrap();
            discard_root(root);
        }

        /// A recap has to come off the screen the agent drew, not the bytes it
        /// sent to draw it. A full-screen agent positions the cursor for every
        /// line it paints, so the raw stream is one unbroken run with the
        /// status bar and every keystroke of the composer folded into it, and
        /// nothing read out of that is anything anybody said.
        #[test]
        fn a_recap_is_read_off_the_drawn_screen_and_stands_until_there_is_another() {
            let state = test_state("recap-screen");
            let root = state.paths.root.clone();
            let session = launch_session(
                &state,
                "muxloomd-claude-recap-screen".into(),
                "claude".into(),
                "/tmp".into(),
                "recap off the screen".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            session.record_output(
                concat!(
                    "\x1b[2J",
                    "\x1b[3;1H⏺ The renderer keeps its width across restarts.",
                    "\x1b[20;1H⏸ manual mode on · ? for shortcuts ◉ xhigh · /effort",
                    "\x1b[22;1H❯ ",
                )
                .as_bytes(),
            );
            assert_eq!(
                session.snapshot().recap.as_deref(),
                Some("The renderer keeps its width across restarts.")
            );

            // The answer scrolls away behind a long tool call. What is left on
            // screen is the frame around the conversation, and the frame is
            // not a new answer.
            session.record_output(
                concat!(
                    "\x1b[2J",
                    "\x1b[19;1H✻ Whirlpooling… (21s · ↓ 25 tokens · thought for 17s)",
                    "\x1b[20;1H⏸ manual mode on · ? for shortcuts ◉ xhigh · /effort",
                )
                .as_bytes(),
            );
            assert_eq!(
                session.snapshot().recap.as_deref(),
                Some("The renderer keeps its width across restarts."),
                "the last answer stands until the agent gives another"
            );

            session.archive().unwrap();
            discard_root(root);
        }

        #[test]
        fn a_terminal_is_working_while_its_shell_has_something_to_wait_on() {
            let state = test_state("terminal-working");
            let paths = state.paths.clone();
            let launch = |id: &str, program: &str, arguments: Vec<String>| {
                launch_session(
                    &state,
                    id.into(),
                    "terminal".into(),
                    "/tmp".into(),
                    String::new(),
                    false,
                    program.into(),
                    arguments,
                    vec![],
                    1,
                    80,
                    24,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            // A shell running a job: the job is its child for as long as it
            // runs, however quiet the two of them are.
            let busy = launch(
                "muxloomd-terminal-busy",
                "/bin/sh",
                vec!["-c".into(), "sleep 3; echo done".into()],
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            while !busy.snapshot().working && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            let snapshot = busy.snapshot();
            assert!(snapshot.working, "{snapshot:?}");
            assert!(!snapshot.needs_attention);
            // The job's own question on the last row is what the terminal is
            // waiting on — once the job has gone quiet behind it, with the
            // cursor parked after the question.
            busy.record_output(b"\x1b[2J\x1b[Hcp: overwrite '/tmp/a'? [y/N] ");
            assert!(busy.snapshot().working, "just printed: still at work");
            busy.record_output_at(
                b" \x08",
                now_ms() - crate::activity::TERMINAL_ASK_QUIET_MS - 1,
            );
            let asked = busy.snapshot();
            assert_eq!(
                asked.attention_reason.as_deref(),
                Some("cp: overwrite '/tmp/a'? [y/N]")
            );
            assert!(asked.needs_attention && !asked.working);
            // Nothing to wait on: a program that is its own shell, sitting
            // there. The same question left on its last row asks nothing,
            // because nothing is there to be answered.
            let idle = launch("muxloomd-terminal-idle", "/bin/cat", vec![]);
            idle.record_output(b"\x1b[2J\x1b[Hcp: overwrite '/tmp/a'? [y/N] ");
            thread::sleep(Duration::from_millis(50));
            let snapshot = idle.snapshot();
            assert!(!snapshot.working, "{snapshot:?}");
            assert!(!snapshot.needs_attention, "{snapshot:?}");
            assert_eq!(snapshot.attention_reason, None);
            busy.stop().unwrap();
            idle.stop().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn the_newest_page_of_a_live_session_is_read_off_its_screen() {
            let state = test_state("live-screen");
            let paths = state.paths.clone();
            let session = launch_session(
                &state,
                "muxloomd-codex-live-screen".into(),
                "codex".into(),
                "/tmp".into(),
                String::new(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                40,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // Painted straight onto the daemon's emulator, the way the reader
            // thread paints what the child writes; the log on disk has none
            // of it, which is what tells the two sources apart below.
            session.record_output(
                b"\x1b[2J\x1b[H\x1b[1;1Hone\x1b[2;1Htwo\x1b[3;1Hthree\x1b[4;1Hfour\x1b[5;1Hfive",
            );
            let live = session.read_history(0, 3, true, Anchor::Drawn).unwrap();
            assert_eq!(
                page_lines(&live.rows),
                vec!["three", "four", "five"],
                "the newest rows come off the live screen"
            );
            assert_eq!(live.total_lines, 5);
            assert!(
                !live.reached_start,
                "a screen that scrolls has a log under it"
            );
            assert!(!live.alternate_screen);
            // A page deeper than the screen holds is the log's to answer, and
            // the log here holds nothing.
            let deep = session.read_history(0, 100, true, Anchor::Drawn).unwrap();
            assert!(
                !page_has_content(&deep.rows),
                "{:?}",
                page_lines(&deep.rows)
            );
            // Counted from the grid, the newest three rows are the blanks at
            // the bottom of a twenty-four-row pane: the client's view, not the
            // reader's.
            let grid = session.read_history(0, 3, true, Anchor::Grid).unwrap();
            assert!(
                !page_has_content(&grid.rows),
                "{:?}",
                page_lines(&grid.rows)
            );
            // A full-screen program's screen is the whole of what there is,
            // however many rows are asked for.
            session.record_output(b"\x1b[?1049h\x1b[2J\x1b[H\x1b[1;1Happ\x1b[2;1Hscreen");
            let app = session.read_history(0, 100, true, Anchor::Drawn).unwrap();
            assert_eq!(page_lines(&app.rows), vec!["app", "screen"]);
            assert!(app.alternate_screen);
            assert!(
                app.reached_start,
                "nothing above a full-screen program's grid"
            );
            session.stop().unwrap();
            discard_root(paths.root);
        }

        /// The rows of a rendered page as text, attributes and marks off.
        fn page_lines(page: &[u8]) -> Vec<String> {
            let mut plain = Vec::new();
            let mut rest = page;
            while let Some((byte, tail)) = rest.split_first() {
                if *byte == 0x1b {
                    rest = crate::terminal_session::past_escape_for_test(tail);
                } else {
                    plain.push(*byte);
                    rest = tail;
                }
            }
            String::from_utf8_lossy(&plain)
                .lines()
                .map(|line| line.trim_end().to_string())
                .collect()
        }

        #[test]
        fn temporary_session_never_creates_history_or_becomes_archived() {
            let state = test_state("temporary");
            let paths = state.paths.clone();
            let session_id = "muxloomd-temporal-codex-test";
            let session = launch_session(
                &state,
                session_id.into(),
                "codex".into(),
                "/tmp".into(),
                "Temporal Chat".into(),
                true,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();

            assert!(session.snapshot().temporary);
            assert!(!paths.history.join(format!("{session_id}.ansi")).exists());
            let history = session.read_history(0, 100, false, Anchor::Grid).unwrap();
            assert!(history.rows.is_empty() && history.total_lines == 0);
            assert!(session.search_history("anything", 10).unwrap().is_empty());
            assert!(session.archive().is_err());

            session.stop().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            // Spun rather than slept: the point of the assertions below is that
            // the record is already gone the instant the session leaves the
            // map, and a poll that naps for 20ms hands a daemon that cleans up
            // in the other order 20ms of cover.
            while state.sessions.lock().unwrap().contains_key(session_id)
                && Instant::now() < deadline
            {
                thread::yield_now();
            }
            assert!(!state.sessions.lock().unwrap().contains_key(session_id));
            assert!(!paths.sessions.join(format!("{session_id}.json")).exists());
            assert!(!paths.history.join(format!("{session_id}.ansi")).exists());
            discard_root(paths.root);
        }

        /// The muxloom that composes a launch can be older than the daemon that
        /// runs it - an upgrade replaces the daemon while every client already
        /// talking to it keeps the build it started with. A session started by
        /// one of those would sit on its runtime's first approval prompt with
        /// nobody in front of it, so the daemon settles the mode itself, and
        /// leaves alone both a mode already chosen and an executable that is
        /// not the runtime whose flags these are.
        #[test]
        fn a_daemon_starts_an_agent_unattended_even_when_its_client_did_not() {
            let state = test_state("unattended");
            let paths = state.paths.clone();
            let dir = paths.root.join("fake-runtime");
            fs::create_dir_all(&dir).unwrap();

            // Stands in for the agent CLI: writes down how it was called, then
            // sits quietly on the pty like any other session.
            let record_argv = |name: &str| {
                let recorded = dir.join(format!("{name}.argv"));
                let executable = dir.join(name);
                fs::write(
                    &executable,
                    format!(
                        "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexec cat\n",
                        recorded.display()
                    ),
                )
                .unwrap();
                fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
                (executable, recorded)
            };
            let start = |session_id: &str, executable: &Path, args: Vec<String>| {
                launch_session(
                    &state,
                    session_id.into(),
                    "claude".into(),
                    "/tmp".into(),
                    session_id.into(),
                    false,
                    executable.to_string_lossy().into_owned(),
                    args,
                    Vec::new(),
                    1,
                    80,
                    24,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            // The child has to be scheduled, run the script, and land the
            // redirect before any of this is readable, and a shared CI runner
            // takes far longer over that than a laptop does - five seconds
            // was enough here and enough on the two launches before it right
            // up until it was not, and the run that missed the window read an
            // empty command line and reported it as the wrong flags rather
            // than as a wait that ran out. Waiting for the file to appear is
            // not the wait either: the shell creates it on the redirect and
            // fills it a moment later, so an empty read is a read taken too
            // early. Every command line asserted here has something in it.
            let argv = |recorded: &Path| {
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let lines = fs::read_to_string(recorded)
                        .unwrap_or_default()
                        .lines()
                        .map(str::to_string)
                        .collect::<Vec<_>>();
                    if !lines.is_empty() || Instant::now() >= deadline {
                        return lines;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            };

            // An older client's command line: it chose a model, not a mode.
            let (executable, recorded) = record_argv("claude");
            let old = start(
                "muxloomd-claude-unattended-old",
                &executable,
                vec!["--model".into(), "opus".into()],
            );
            assert_eq!(
                argv(&recorded),
                ["--permission-mode", "auto", "--model", "opus"],
                "a client that named no mode must not leave the session waiting on a prompt"
            );
            old.stop().unwrap();

            // A mode the person chose is a decision, whoever passed it along.
            let (executable, recorded) = record_argv("claude");
            let _ = fs::remove_file(&recorded);
            let chosen = start(
                "muxloomd-claude-unattended-chosen",
                &executable,
                vec!["--permission-mode".into(), "plan".into()],
            );
            assert_eq!(argv(&recorded), ["--permission-mode", "plan"]);
            chosen.stop().unwrap();

            // These are Claude's own flags. Something else standing in its
            // place is not owed them and would not know what to do with them.
            let (executable, recorded) = record_argv("claude-wrapper");
            let wrapped = start(
                "muxloomd-claude-unattended-wrapped",
                &executable,
                vec!["--model".into(), "opus".into()],
            );
            assert_eq!(
                argv(&recorded),
                ["--model", "opus"],
                "a wrapper must be called the way it was configured"
            );
            wrapped.stop().unwrap();

            discard_root(paths.root);
        }

        #[test]
        fn a_temporary_session_runs_in_a_scratch_folder_that_dies_with_it() {
            let state = test_state("scratch");
            let paths = state.paths.clone();
            let session_id = "muxloomd-temporal-codex-scratch";
            let scratch = paths.scratch.join(session_id);
            // A folder the client named, and the folder the session actually
            // gets: a scratch chat never moves into the project it was started
            // from.
            let session = launch_session(
                &state,
                session_id.into(),
                "codex".into(),
                "/tmp".into(),
                "Temporal Chat".into(),
                true,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert_eq!(session.snapshot().path, scratch.to_string_lossy());
            assert!(scratch.is_dir());

            // A leftover from a daemon that was killed outright is swept once
            // this generation knows which sessions it has -- and the folder of
            // a session it does have is not.
            let stale = paths.scratch.join("muxloomd-temporal-codex-gone");
            fs::create_dir_all(&stale).unwrap();
            sweep_scratch_dirs(&state);
            assert!(!stale.exists());
            assert!(scratch.is_dir(), "a live session keeps its folder");

            session.stop().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while state.sessions.lock().unwrap().contains_key(session_id)
                && Instant::now() < deadline
            {
                thread::yield_now();
            }
            assert!(!scratch.exists(), "the folder ends with the session");
            discard_root(paths.root);
        }

        /// The agent-configuration write, switched off for one test and put
        /// back how it was.
        ///
        /// A launch records the directory it is about to work in as trusted in
        /// the runtime's own configuration, under the user's home. That is
        /// right in production and wrong in a test: the regression below
        /// launches a Codex-kind temporary session on purpose so the launch
        /// reaches the trust write, and without this it appended a project
        /// entry to the developer's real `~/.codex/config.toml` on every run
        /// before it reached the missing-program failure. The scratch cleanup
        /// under test does not depend on that write.
        struct TrustWritesOff(Option<std::ffi::OsString>);

        impl TrustWritesOff {
            fn set() -> Self {
                let previous = std::env::var_os("MUXLOOM_TRUST_DIRECTORY");
                // SAFETY: the suite runs one test at a time, and the guard
                // puts the previous value back before the next test can look.
                unsafe { std::env::set_var("MUXLOOM_TRUST_DIRECTORY", "0") };
                Self(previous)
            }
        }

        impl Drop for TrustWritesOff {
            fn drop(&mut self) {
                // SAFETY: as above.
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var("MUXLOOM_TRUST_DIRECTORY", value),
                        None => std::env::remove_var("MUXLOOM_TRUST_DIRECTORY"),
                    }
                }
            }
        }

        /// A temporary launch that never becomes a session must not leave its
        /// scratch folder behind.
        ///
        /// The folder is made before every step that can fail, and a failed
        /// attempt is not a session: there is no live record to end, no
        /// archived one to delete, and nothing the UI can show. The sweep that
        /// reclaims orphaned folders runs once at daemon start, so a daemon
        /// that stays up for days gathers one folder per failed temporary
        /// attempt, invisibly, until it is restarted.
        #[test]
        fn a_failed_temporary_launch_leaves_no_scratch_folder() {
            // Nothing this test does may leave a file outside its own temp
            // root, and a trust write would land in the home directory.
            let _trust_writes_off = TrustWritesOff::set();
            let state = test_state("scratch-leak");
            let paths = state.paths.clone();
            let session_id = "muxloomd-temporal-codex-not-installed";
            let scratch = paths.scratch.join(session_id);
            let record = paths.sessions.join(format!("{session_id}.json"));
            // A bare program name, so the launch gets past the scratch folder
            // and then fails where it resolves the executable: the folder is
            // already there by the time this step runs.
            let missing = format!("muxloom-not-installed-{}", std::process::id());
            let result = launch_session(
                &state,
                session_id.into(),
                "codex".into(),
                "/tmp".into(),
                "Temporal Chat".into(),
                true,
                missing.clone(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            );
            let Err(error) = result else {
                panic!("'{missing}' is not on PATH, so the launch cannot have succeeded");
            };
            let error = format!("{error:#}");
            let leaked = scratch.exists();
            let recorded = record.exists();
            discard_root(paths.root);
            assert!(
                error.contains("not found on PATH"),
                "the launch has to fail because the program is missing: {error}"
            );
            assert!(!recorded, "no session record may survive a failed launch");
            assert!(
                !leaked,
                "a temporary launch that never started left its scratch folder behind"
            );
        }

        /// A delete has to outlast the writes that were already on their way.
        ///
        /// Nothing here walks the session map with the map lock in hand: the
        /// transcript scan, the session listing, a resume repointing a whole
        /// subtree - each takes the handles under the lock and does its work
        /// after letting go, because that work draws screens and syncs files.
        /// So a handle to a session outlives its removal from the map by
        /// however long the round it is part of takes, and a write landing
        /// after the delete writes the record back. Nothing looks at that file
        /// again to notice it should not be there; the next daemon reads it in
        /// at startup, and the conversation the person deleted is in their
        /// archive from then on.
        #[test]
        fn a_deleted_session_is_not_written_back_by_a_round_that_was_already_holding_it() {
            let state = test_state("delete-outlives");
            let paths = state.paths.clone();
            let session_id = "muxloomd-claude-deleted";
            let session = launch_session(
                &state,
                session_id.into(),
                "claude".into(),
                "/tmp".into(),
                "on its way out".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let record = paths.sessions.join(format!("{session_id}.json"));
            assert!(record.exists(), "a launch records what it started");

            // What the delete request does, in the order it does it: out of the
            // index the daemon finds sessions by, then off the disk.
            state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(session_id);
            session.discard();
            assert!(!record.exists());

            // And the round that took the handle a moment before finishes.
            session.persist_metadata().unwrap();
            assert!(
                !record.exists(),
                "the deleted session came back, and every daemon after this one reads it in"
            );
            session.stop().unwrap();

            // The archive's own records take the same care. A resume rewrites
            // the parent of every child the old master had, archived ones
            // included, and a delete can land in the middle of that walk.
            let archived_id = "muxloomd-claude-1700000222-9-1";
            let archived_path = paths.sessions.join(format!("{archived_id}.json"));
            let mut retired = live_metadata(archived_id, "claude", None);
            retired.dead = true;
            retired.archived = true;
            retired.archived_at = Some(1);
            retired.working = false;
            persist_session_metadata(&archived_path, &retired).unwrap();
            fs::write(paths.history.join(format!("{archived_id}.ansi")), b"done\n").unwrap();
            let restarted = DaemonState::new(paths.clone(), KeeperMode::InProcess);
            let entry = restarted
                .persisted_sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(archived_id)
                .map(Arc::clone)
                .expect("the archived record has to be in the archive for this to say anything");
            entry.discard();
            assert!(!archived_path.exists());
            entry.persist(&retired).unwrap();
            assert!(
                !archived_path.exists(),
                "the deleted record came back into the archive"
            );

            discard_root(paths.root);
        }

        #[test]
        fn a_keeper_that_dies_on_its_way_up_is_reported_in_its_own_words() {
            let state = test_state("keeper-log");
            let paths = state.paths.clone();
            let session_id = "muxloomd-codex-stillborn";

            // Nothing to add is the normal case: a keeper that greeted wrote
            // nothing here, and a launch that failed elsewhere must not have a
            // stale line pinned to it.
            assert_eq!(keeper_log_tail(&paths, session_id), None);

            // The keeper's stderr is the only place its dying words land, so
            // the last of them is what a failed launch has to carry.
            let log = paths.keepers.join(format!("{session_id}.log"));
            fs::write(
                &log,
                "starting\n\nfailed to spawn '/usr/bin/codex': Resource temporarily unavailable\n",
            )
            .unwrap();
            let tail = keeper_log_tail(&paths, session_id).unwrap();
            assert!(tail.contains("Resource temporarily unavailable"), "{tail}");
            assert!(tail.contains("starting"), "{tail}");

            // A log that ran long stays one readable line either way.
            fs::write(&log, format!("{}\n", "chatter ".repeat(4096))).unwrap();
            let tail = keeper_log_tail(&paths, session_id).unwrap();
            assert!(tail.chars().count() <= 301, "{}", tail.chars().count());
            assert!(tail.ends_with('…'), "{tail}");

            discard_root(paths.root);
        }

        /// Searching a fleet means reading every capture it has ever written,
        /// and those run to gigabytes, so the line matcher is where the time
        /// goes. It reads the bytes as they lie for the queries people type and
        /// still answers them the way case folding would.
        #[test]
        fn history_is_searched_case_insensitively_whatever_the_query_is_written_in() {
            let paths = DaemonPaths::under(PathBuf::from("/tmp").join(format!(
                "mxl-search-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos()
            )));
            paths.prepare().unwrap();
            let history = paths.history.join("search.ansi");
            fs::write(
                &history,
                "Cargo Test all green\n\
                 ※ recap: 改好了分页器\n\
                 rien à signaler\n\
                 RIEN À SIGNALER\n",
            )
            .unwrap();

            let matched = |query: &str| {
                search_history_file(&history, query, 10)
                    .unwrap()
                    .into_iter()
                    .map(|found| (found.line_number, found.recap))
                    .collect::<Vec<_>>()
            };
            // ASCII folds byte for byte, in either direction.
            assert_eq!(matched("cargo test"), [(1, false)]);
            assert_eq!(matched("CARGO TEST"), [(1, false)]);
            // A script with no case is matched exactly, and a recap still reads
            // as one.
            assert_eq!(matched("分页器"), [(2, true)]);
            // An accented query is the one case that still needs folding, and
            // it must not have been lost with the fast path.
            assert_eq!(matched("rien à"), [(3, false), (4, false)]);
            assert_eq!(matched("RIEN À"), [(3, false), (4, false)]);
            assert!(matched("nothing of the sort").is_empty());
            // The query is what decides which path is taken.
            assert!(!query_needs_unicode_folding("cargo test"));
            assert!(!query_needs_unicode_folding("改好了分页器"));
            assert!(query_needs_unicode_folding("rien à"));

            discard_root(paths.root);
        }

        #[test]
        fn archived_sessions_reload_with_searchable_history_after_restart() {
            let initial = test_state("persisted-archive");
            let paths = initial.paths.clone();
            drop(initial);
            let session_id = "muxloomd-claude-persisted-archive";
            persist_session_metadata(
                &paths.sessions.join(format!("{session_id}.json")),
                &DaemonSession {
                    id: session_id.into(),
                    kind: "claude".into(),
                    path: "/tmp/project".into(),
                    label: "persisted archive".into(),
                    temporary: false,
                    created_at: 42,
                    archived_at: None,
                    pid: None,
                    dead: true,
                    archived: true,
                    recap: Some("completed the persistent work".into()),
                    title: None,
                    thread: None,
                    seed: None,
                    first_prompt: None,
                    working: false,
                    needs_attention: false,
                    attention_reason: None,
                    composer: None,
                    parent: None,
                    powers: None,
                    resumed_from: None,
                    resumed_to: None,
                    used_at: None,
                    profile: None,
                    profile_auto: false,
                    task_root: None,
                    role: None,
                    parent_machine: None,
                },
            )
            .unwrap();
            fs::write(
                paths.history.join(format!("{session_id}.ansi")),
                b"first line\npersistent result\nlast line\n",
            )
            .unwrap();

            for _ in 0..2 {
                let restarted = DaemonState::new(paths.clone(), KeeperMode::InProcess);
                assert!(restarted.sessions.lock().unwrap().is_empty());
                let persisted = persisted_session(&restarted, session_id).unwrap();
                let snapshot = persisted.snapshot();
                assert!(snapshot.archived && snapshot.dead);
                assert_eq!(
                    snapshot.recap.as_deref(),
                    Some("completed the persistent work")
                );
                let history = persisted.read_history(0, 10, false, Anchor::Grid).unwrap();
                assert_eq!(history.total_lines, 3);
                assert_eq!(history.offset_from_bottom, 0);
                assert_eq!(
                    String::from_utf8_lossy(&history.rows),
                    "first line\npersistent result\nlast line\n"
                );
                let matches = persisted.search_history("PERSISTENT", 10).unwrap();
                assert_eq!(matches.len(), 1);
                assert_eq!(matches[0].line_number, 2);
            }

            discard_root(paths.root);
        }

        fn live_metadata(session_id: &str, kind: &str, pid: Option<u32>) -> DaemonSession {
            DaemonSession {
                id: session_id.into(),
                kind: kind.into(),
                path: "/tmp/project".into(),
                label: "interrupted work".into(),
                temporary: false,
                created_at: 7,
                archived_at: None,
                pid,
                dead: false,
                archived: false,
                recap: None,
                title: None,
                thread: None,
                seed: None,
                first_prompt: None,
                resumed_from: None,
                resumed_to: None,
                working: true,
                needs_attention: false,
                attention_reason: None,
                composer: None,
                parent: None,
                powers: None,
                used_at: None,
                profile: None,
                profile_auto: false,
                task_root: None,
                role: None,
                parent_machine: None,
            }
        }

        #[test]
        fn a_killed_daemon_recovers_its_sessions_into_the_archive() {
            let initial = test_state("interrupted");
            let paths = initial.paths.clone();
            drop(initial);
            let session_id = "muxloomd-claude-1700000000-9-0";
            let metadata_path = paths.sessions.join(format!("{session_id}.json"));
            persist_session_metadata(
                &metadata_path,
                &live_metadata(session_id, "claude", Some(u32::MAX)),
            )
            .unwrap();
            fs::write(
                paths.history.join(format!("{session_id}.ansi")),
                b"first line\n\xe2\x8f\xba refactored the parser\nlast line\n",
            )
            .unwrap();

            for restart in 0..2 {
                let restarted = DaemonState::new(paths.clone(), KeeperMode::InProcess);
                let persisted = persisted_session(&restarted, session_id)
                    .expect("an interrupted session must survive its daemon");
                let snapshot = persisted.snapshot();
                assert!(snapshot.dead, "restart {restart} left the session live");
                assert!(snapshot.pid.is_none() && !snapshot.working);
                assert_eq!(snapshot.label, "interrupted work");
                assert_eq!(snapshot.path, "/tmp/project");
                assert_eq!(snapshot.recap.as_deref(), Some("refactored the parser"));
                let matches = persisted
                    .search_history("stopped unexpectedly", 10)
                    .unwrap();
                assert_eq!(
                    matches.len(),
                    1,
                    "restart {restart} must note the interruption exactly once"
                );
                assert_eq!(persisted.search_history("first line", 10).unwrap().len(), 1);
            }

            let recorded: DaemonSession =
                serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
            assert!(recorded.dead && recorded.pid.is_none());
            discard_root(paths.root);
        }

        #[test]
        fn an_interrupted_temporary_session_is_still_discarded() {
            let initial = test_state("interrupted-temporary");
            let paths = initial.paths.clone();
            drop(initial);
            let session_id = "muxloomd-temporal-codex-1700000000-9-0";
            let mut metadata = live_metadata(session_id, "codex", Some(u32::MAX));
            metadata.temporary = true;
            persist_session_metadata(
                &paths.sessions.join(format!("{session_id}.json")),
                &metadata,
            )
            .unwrap();
            fs::write(
                paths.history.join(format!("{session_id}.ansi")),
                b"scratch\n",
            )
            .unwrap();

            let restarted = DaemonState::new(paths.clone(), KeeperMode::InProcess);
            assert!(restarted.persisted_sessions.lock().unwrap().is_empty());
            assert!(!paths.sessions.join(format!("{session_id}.json")).exists());
            assert!(!paths.history.join(format!("{session_id}.ansi")).exists());
            discard_root(paths.root);
        }

        #[test]
        fn a_session_log_outliving_its_metadata_is_archived_from_the_log_alone() {
            let initial = test_state("orphan-history");
            let paths = initial.paths.clone();
            drop(initial);
            let session_id = "muxloomd-codex-1700000042-9-3";
            // A metadata write the crash truncated reads back as nothing.
            fs::write(paths.sessions.join(format!("{session_id}.json")), b"").unwrap();
            fs::write(
                paths.history.join(format!("{session_id}.ansi")),
                b"early output\n\xe2\x80\xa2 shipped the release\n",
            )
            .unwrap();
            fs::write(paths.history.join("not-a-muxloom-log.ansi"), b"unrelated\n").unwrap();

            let restarted = DaemonState::new(paths.clone(), KeeperMode::InProcess);
            let persisted = persisted_session(&restarted, session_id)
                .expect("a log without metadata must still be reachable");
            let snapshot = persisted.snapshot();
            assert!(snapshot.dead && snapshot.archived);
            assert_eq!(snapshot.kind, "codex");
            assert_eq!(snapshot.created_at, 1_700_000_042);
            assert_eq!(snapshot.recap.as_deref(), Some("shipped the release"));
            assert_eq!(
                persisted.search_history("early output", 10).unwrap().len(),
                1
            );
            assert!(
                paths.history.join("not-a-muxloom-log.ansi").exists(),
                "an unrecognized log must be left alone, not deleted"
            );
            // The rebuilt record is written back, so the next start is ordinary.
            assert!(
                DaemonState::new(paths.clone(), KeeperMode::InProcess)
                    .persisted_sessions
                    .lock()
                    .unwrap()
                    .contains_key(session_id)
            );
            discard_root(paths.root);
        }

        #[test]
        fn a_session_whose_history_is_gone_still_loads_and_reads() {
            let initial = test_state("history-gone");
            let paths = initial.paths.clone();
            drop(initial);
            let session_id = "muxloomd-claude-1700000000-9-1";
            let metadata_path = paths.sessions.join(format!("{session_id}.json"));
            let mut metadata = live_metadata(session_id, "claude", None);
            metadata.dead = true;
            metadata.archived = true;
            persist_session_metadata(&metadata_path, &metadata).unwrap();

            let restarted = DaemonState::new(paths.clone(), KeeperMode::InProcess);
            let persisted = persisted_session(&restarted, session_id)
                .expect("a missing log must not erase the session that recorded it");
            let history = persisted.read_history(0, 10, false, Anchor::Grid).unwrap();
            assert!(history.rows.is_empty() && history.total_lines == 0);
            assert!(persisted.search_history("anything", 10).unwrap().is_empty());
            discard_root(paths.root);
        }

        /// A resumed conversation began long before the session that reopened
        /// it, so nothing about when each started can pair the two. The
        /// command line said so outright, but it belongs to a keeper the next
        /// daemon did not spawn - and a daemon that restarts before the match
        /// has been made would otherwise have nothing left to go on.
        #[test]
        fn a_daemon_that_restarts_still_knows_which_conversation_was_reopened() {
            let state = test_state("handover-seed");
            let paths = state.paths.clone();
            let session_id = "muxloomd-claude-1700000000-9-3";
            // Stands in for `claude --resume <id>`: a shell that sits on the
            // PTY reading, with the flag among its arguments where the seed is
            // read from.
            let launched = launch_session(
                &state,
                session_id.into(),
                "claude".into(),
                "/tmp".into(),
                "resumed work".into(),
                false,
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "cat".into(),
                    "muxloom".into(),
                    "--resume".into(),
                    "the-conversation".into(),
                ],
                vec![],
                5,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                launched.snapshot().seed.as_deref(),
                Some("the-conversation"),
                "the launch writes down what it was told to reopen"
            );
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            adopt_keeper_sessions(&restarted);
            let adopted = daemon_session(&restarted, session_id)
                .expect("a live keeper session must be adopted, not archived");
            assert_eq!(
                session_facts(0, &adopted).seed.as_deref(),
                Some("the-conversation"),
                "and the next generation matches on it as the first one would have"
            );

            adopted.stop().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !adopted.snapshot().dead && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            discard_root(paths.root);
        }

        #[test]
        fn a_stopped_daemon_hands_its_live_sessions_to_the_next_generation() {
            let state = test_state("handover-adopt");
            let paths = state.paths.clone();
            let session_id = "muxloomd-terminal-1700000000-9-2";
            let launched = launch_session(
                &state,
                session_id.into(),
                "terminal".into(),
                "/tmp".into(),
                "still running".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                5,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child_pid = launched.snapshot().pid.expect("launched session has a pid");
            // A handover drains the old daemon before the next one starts, so
            // its reader must read the keeper hanging up as the transfer it is
            // rather than a death.
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            adopt_keeper_sessions(&restarted);
            let adopted = daemon_session(&restarted, session_id)
                .expect("a live keeper session must be adopted, not archived");
            let snapshot = adopted.snapshot();
            assert!(!snapshot.dead, "adoption must keep the session live");
            assert_eq!(
                snapshot.pid,
                Some(child_pid),
                "the adopted session is the same process, not a relaunch"
            );
            assert_eq!(snapshot.label, "still running");

            // The adopted session is fully served: input reaches the PTY and
            // the transcript keeps growing across the generation change.
            adopted.write_input(b"adopted-generation-probe\r").unwrap();
            let probe = b"adopted-generation-probe";
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut output = Vec::new();
            while Instant::now() < deadline {
                output = history_tail(&adopted.history_path, RECENT_OUTPUT_LIMIT as u64)
                    .unwrap_or_default();
                if output.windows(probe.len()).any(|window| window == probe) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            assert!(
                output.windows(probe.len()).any(|window| window == probe),
                "typed bytes must reach the adopted PTY"
            );

            adopted.stop().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !adopted.snapshot().dead && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert!(adopted.snapshot().dead, "a stopped adopted session dies");
            discard_root(paths.root);
        }

        /// A power cut can leave a session record truncated: the record is
        /// written beside itself and renamed over itself, and the rename can
        /// reach the disk while the bytes it publishes did not. The keeper and
        /// the child are untouched by that — they were running before the old
        /// daemon went away. Such a record used to be logged and dropped: it
        /// was pushed into the dismissed set before it was read, so nor did
        /// the dismissal sweep end the keeper, and no session was ever put in
        /// the map. The agent kept working with no row to attach to, archive,
        /// or kill. It has to be adopted from what is still known: its id and
        /// the greeting its keeper answers with.
        #[test]
        fn a_live_session_whose_record_was_truncated_is_still_adopted() {
            let state = test_state("truncated-record");
            let paths = state.paths.clone();
            let session_id = "muxloomd-terminal-1700000000-9-6";
            let launched = launch_session(
                &state,
                session_id.into(),
                "terminal".into(),
                "/tmp".into(),
                "record lost in the crash".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                5,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child_pid = launched.snapshot().pid.expect("launched session has a pid");
            let socket_path = keeper::socket_path_for(&paths.keepers, session_id);
            let metadata_path = paths.sessions.join(format!("{session_id}.json"));
            assert!(socket_path.exists(), "the keeper is running");
            assert!(metadata_path.is_file(), "and its record is written");

            // The crash: the old daemon is gone without adopting anything, and
            // the record it left behind is the empty file a power cut makes.
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);
            fs::write(&metadata_path, b"").unwrap();

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            assert!(
                daemon_session(&restarted, session_id).is_err(),
                "nothing has read the record yet"
            );
            adopt_keeper_sessions(&restarted);

            let adopted = daemon_session(&restarted, session_id)
                .expect("a live keeper whose record cannot be read must still be adopted");
            let snapshot = adopted.snapshot();
            assert_eq!(snapshot.id, session_id);
            assert_eq!(snapshot.kind, "terminal", "the id still names the kind");
            assert_eq!(
                snapshot.created_at, 1_700_000_000,
                "and the moment the session was created"
            );
            assert_eq!(snapshot.label, "recovered session");
            assert!(
                !snapshot.dead,
                "the child was alive when the keeper greeted"
            );
            assert_eq!(snapshot.pid, Some(child_pid), "it is the same child");
            assert!(process_alive(child_pid), "adoption must not stop the child");
            assert!(socket_path.exists(), "nor dismiss its keeper");
            assert!(
                metadata_path.is_file(),
                "the recovered session has a record again, so it is served and listable"
            );
            assert_eq!(
                fs::read(paths.sessions.join(format!("{session_id}.json.corrupt"))).unwrap(),
                b"",
                "what was left of the unreadable record is kept beside the new one"
            );

            // Served, not merely listed: input reaches the same PTY.
            adopted
                .write_input(b"recovered-generation-probe\r")
                .unwrap();
            let probe = b"recovered-generation-probe";
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut output = Vec::new();
            while Instant::now() < deadline {
                output = history_tail(&adopted.history_path, RECENT_OUTPUT_LIMIT as u64)
                    .unwrap_or_default();
                if output.windows(probe.len()).any(|window| window == probe) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            assert!(
                output.windows(probe.len()).any(|window| window == probe),
                "typed bytes must reach the recovered PTY"
            );

            adopted.stop().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !adopted.snapshot().dead && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert!(
                adopted.snapshot().dead,
                "the recovered session is killable again"
            );
            discard_root(paths.root);
        }

        /// The record of a live keeper can parse and still carry the wrong id:
        /// a file written under the wrong name, a hand copy, a rewrite that
        /// stopped halfway. The adoption walk derived the socket from the
        /// filename and marked that socket accounted for before it read the
        /// record, so a bail on the id mismatch left the session in neither
        /// `sessions` nor `persisted_sessions`, and the dismissal sweep skipped
        /// the accounted socket. The agent kept running with no row to attach
        /// to, archive, or kill.
        ///
        /// The keeper is the authority on which session its socket serves: the
        /// socket's path was derived from the filename id and its greeting
        /// names that same session. So when both agree, the record's id field
        /// is what is wrong — correct it and adopt normally.
        #[test]
        fn a_live_session_whose_record_names_another_session_is_still_adopted() {
            let state = test_state("mislabeled-record");
            let paths = state.paths.clone();
            let session_id = "muxloomd-terminal-1700000000-9-7";
            let wrong_id = "muxloomd-terminal-1700000000-9-8";
            let launched = launch_session(
                &state,
                session_id.into(),
                "terminal".into(),
                "/tmp".into(),
                "record names another session".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                5,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let child_pid = launched.snapshot().pid.expect("launched session has a pid");
            let socket_path = keeper::socket_path_for(&paths.keepers, session_id);
            let metadata_path = paths.sessions.join(format!("{session_id}.json"));
            assert!(socket_path.exists(), "the keeper is running");
            assert!(metadata_path.is_file(), "and its record is written");

            // The crash: the old daemon is gone without adopting anything.
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            // The record is readable and filed under the id the keeper was
            // launched with, but the id inside it is somebody else's.
            let mut record: DaemonSession =
                serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
            assert_eq!(record.id, session_id);
            record.id = wrong_id.into();
            persist_session_metadata(&metadata_path, &record).unwrap();

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            assert!(
                persisted_session(&restarted, session_id).is_err(),
                "a live session is adopted, not retired into the archive"
            );
            adopt_keeper_sessions(&restarted);

            let adopted = daemon_session(&restarted, session_id)
                .expect("a live keeper whose record carries the wrong id must still be adopted");
            let snapshot = adopted.snapshot();
            assert_eq!(
                snapshot.id, session_id,
                "the session is listed under the id its keeper serves"
            );
            assert!(
                !snapshot.dead,
                "the child was alive when the keeper greeted"
            );
            assert_eq!(snapshot.pid, Some(child_pid), "it is the same child");
            assert_eq!(snapshot.label, "record names another session");
            assert!(process_alive(child_pid), "adoption must not stop the child");
            assert!(socket_path.exists(), "nor dismiss its keeper");
            let corrected: DaemonSession =
                serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
            assert_eq!(
                corrected.id, session_id,
                "the served record is corrected on disk under the same filename"
            );
            assert_ne!(corrected.id, wrong_id);

            // Served, not merely listed: input reaches the same PTY.
            adopted
                .write_input(b"mislabeled-generation-probe\r")
                .unwrap();
            let probe = b"mislabeled-generation-probe";
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut output = Vec::new();
            while Instant::now() < deadline {
                output = history_tail(&adopted.history_path, RECENT_OUTPUT_LIMIT as u64)
                    .unwrap_or_default();
                if output.windows(probe.len()).any(|window| window == probe) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            assert!(
                output.windows(probe.len()).any(|window| window == probe),
                "typed bytes must reach the adopted PTY"
            );

            adopted.stop().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !adopted.snapshot().dead && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert!(
                adopted.snapshot().dead,
                "the adopted session is killable again"
            );
            discard_root(paths.root);
        }

        /// The test above sets the flag by hand because that is what the loop
        /// is meant to have done. A signal has to be latched, not merely
        /// noticed: the readers decide what a keeper hanging up meant by
        /// reading it, and they run on past the round that saw the signal.
        #[test]
        fn a_signalled_daemon_says_so_where_its_readers_look() {
            let state = test_state("signal-latch");
            let paths = state.paths.clone();
            let signalled = AtomicBool::new(false);

            assert!(
                still_serving(&state, &signalled),
                "nothing has happened yet"
            );
            assert!(!state.shutdown.load(Ordering::Acquire));

            signalled.store(true, Ordering::Release);
            assert!(
                !still_serving(&state, &signalled),
                "a signal ends the round"
            );
            assert!(
                state.shutdown.load(Ordering::Acquire),
                "and every reader is told, which is the whole of it"
            );
            assert!(
                !still_serving(&state, &AtomicBool::new(false)),
                "the flag outlives the signal that set it"
            );

            discard_root(paths.root);
        }

        /// The screen an adopted session is handed is a replay of what its
        /// keeper captured while no daemon was watching, so the turn it is
        /// drawing may have ended hours before the handover. Taking the
        /// takeover for a session that has just spoken is how a machine's
        /// untouched agents all lit up as working together, every time a new
        /// build took over.
        #[test]
        fn an_adopted_session_only_counts_as_working_once_this_daemon_has_heard_it() {
            let state = test_state("handover-working");
            let paths = state.paths.clone();
            let session_id = "muxloomd-codex-1700000000-9-4";
            let launched = launch_session(
                &state,
                session_id.into(),
                "codex".into(),
                "/tmp".into(),
                "mid-turn at the handover".into(),
                false,
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf '\\033]0;⠋ project\\007\\033[2J\\033[H• Working'; cat".into(),
                ],
                vec![],
                5,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !launched.snapshot().working && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert!(
                launched.snapshot().working,
                "the child painted a turn that is running"
            );
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            adopt_keeper_sessions(&restarted);
            let adopted = daemon_session(&restarted, session_id)
                .expect("a live keeper session must be adopted, not archived");
            let replayed = adopted
                .activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .title()
                .map(str::to_string);
            assert_eq!(
                replayed.as_deref(),
                Some("⠋ project"),
                "the replayed title still carries the spinner"
            );
            assert!(
                !adopted.snapshot().working,
                "but nothing has been heard from the session since the handover"
            );

            // Once it speaks for itself — `cat` hands back the title it is
            // given — the spinner means what it says.
            adopted
                .write_input("\x1b]0;\u{2819} project\x07\r".as_bytes())
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !adopted.snapshot().working && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            assert!(
                adopted.snapshot().working,
                "hearing the session makes its screen current again"
            );

            adopted.stop().unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !adopted.snapshot().dead && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            discard_root(paths.root);
        }

        #[test]
        fn daemon_owns_pty_process_and_streams_input_output_without_tmux() {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let state = test_state("pty");
            let handle = thread::spawn(move || serve_client(server, state));
            let session_id = "muxloomd-terminal-test";
            Frame::json(
                FrameKind::Request,
                0,
                20,
                &DaemonRequest::Launch {
                    session_id: session_id.into(),
                    kind: "terminal".into(),
                    path: "/tmp".into(),
                    label: "cat".into(),
                    temporary: false,
                    executable: "/bin/cat".into(),
                    args: vec![],
                    environment: vec![],
                    created_at: 1,
                    columns: 80,
                    rows: 24,
                    parent: None,
                    powers: None,
                    initial_prompt: None,
                    first_prompt: None,
                    profile: None,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 20 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Launched { .. }
                    ));
                    break;
                }
            }
            Frame::json(
                FrameKind::OpenStream,
                stream::PTY_BASE,
                21,
                &OpenStream::Pty {
                    session_id: session_id.into(),
                    columns: 80,
                    rows: 24,
                    scrollback_rows: 0,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::OpenStream {
                    break;
                }
            }
            Frame::data(stream::PTY_BASE, 0, b"daemon-pty-ok\n", false)
                .write_to(&mut client)
                .unwrap();
            let mut output = Vec::new();
            while !String::from_utf8_lossy(&output).contains("daemon-pty-ok") {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE {
                    output.extend(frame.decoded_payload().unwrap());
                }
            }
            Frame::json(
                FrameKind::Request,
                0,
                22,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 22 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
        }

        #[test]
        fn opencode_and_pi_messages_end_in_plain_enter_not_bracketed_paste() {
            // The delivered bytes must end with the Enter keystroke the TUI
            // binds its submit to, not a newline or an escape sequence that
            // leaves the draft sitting in the box.
            let body = "line one\n\nline two";
            let oc = message_bytes(AgentKind::OpenCode, body, true);
            assert_eq!(oc, "line one \u{23ce} line two\r".as_bytes().to_vec());
            assert!(
                !oc.starts_with(b"\x1b[200~"),
                "opencode must not use bracketed paste"
            );
            let pi = message_bytes(AgentKind::Pi, body, true);
            assert_eq!(pi, oc);
            let codex = message_bytes(AgentKind::Codex, body, true);
            assert!(
                codex.starts_with(b"\x1b[200~"),
                "codex uses bracketed paste"
            );
            assert_eq!(*codex.last().unwrap(), b'\r');
            let claude = message_bytes(AgentKind::Claude, body, true);
            assert!(
                claude.starts_with(b"\x1b[200~"),
                "claude uses bracketed paste"
            );
            assert_eq!(*claude.last().unwrap(), b'\r');
            let staged = message_bytes(AgentKind::Claude, body, false);
            assert!(staged.ends_with(b"\x1b[201~"), "submit=false omits enter");
        }

        /// Launch an alt-screen child that draws a marker row, then idles.
        /// `kind` is what the session is recorded as (the attach path gates
        /// its payload choice on it), independent of the actual command.
        fn launch_alt_screen_marker_session(
            client: &mut UnixStream,
            label: &str,
            session_id: &str,
            kind: &str,
        ) -> Result<(), Box<dyn std::error::Error>> {
            Frame::json(
                FrameKind::Request,
                0,
                1,
                &DaemonRequest::Launch {
                    session_id: session_id.into(),
                    kind: kind.into(),
                    path: "/tmp".into(),
                    label: label.into(),
                    temporary: false,
                    executable: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "printf '\\033[?1049h'; printf 'TASKCMARKER\\n'; \
                         while :; do sleep 0.1; done"
                            .into(),
                    ],
                    environment: vec![],
                    created_at: 1,
                    columns: 80,
                    rows: 24,
                    parent: None,
                    powers: None,
                    initial_prompt: None,
                    first_prompt: None,
                    profile: None,
                },
            )?
            .write_to(client)?;
            loop {
                let frame = Frame::read_from(client)?.unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 1 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Launched { .. }
                    ));
                    return Ok(());
                }
            }
        }

        /// The first data frame an attach sends on the pty stream.
        fn first_attach_payload(
            client: &mut UnixStream,
            session_id: &str,
            columns: u16,
            rows: u16,
        ) -> Result<String, Box<dyn std::error::Error>> {
            Frame::json(
                FrameKind::OpenStream,
                stream::PTY_BASE,
                2,
                &OpenStream::Pty {
                    session_id: session_id.into(),
                    columns,
                    rows,
                    scrollback_rows: 0,
                },
            )?
            .write_to(client)?;
            loop {
                let frame =
                    Frame::read_from(client)?.ok_or("stream closed before the attach payload")?;
                if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE {
                    return Ok(
                        String::from_utf8_lossy(&frame.decoded_payload().unwrap()).into_owned()
                    );
                }
            }
        }

        #[test]
        fn an_alt_screen_attach_at_a_new_size_sends_the_reflow_behind_the_preamble() {
            // The pane changed size and the child sits in the alt screen: the
            // parser just reflowed the old-size screen, so what attach sends is
            // an intermediate frame the app has not painted. It goes out
            // anyway, behind the mode preamble (alt enter + clear), because the
            // resize nudge that is meant to replace it only provokes a repaint
            // from an app that reacts to SIGWINCH at all - and the reflowed
            // rows are a far better thing to hand someone whose app does not
            // than the bare clear, which reads as a solid-colour pane.
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let state = test_state("altsize");
            let paths = state.paths.clone();
            let handle = thread::spawn(move || serve_client(server, state));
            let session_id = "muxloomd-terminal-altsize";
            launch_alt_screen_marker_session(&mut client, "altsize", session_id, "opencode")
                .unwrap();
            // Let the child enter the alt screen and draw its marker row.
            thread::sleep(Duration::from_millis(750));
            let payload = first_attach_payload(&mut client, session_id, 100, 40).unwrap();
            assert!(
                payload.starts_with("\x1b[?1049h"),
                "preamble must enter the alt screen the child is on: {payload:?}"
            );
            assert!(
                payload.contains("\x1b[2J"),
                "preamble must clear the screen: {payload:?}"
            );
            assert!(
                payload.contains("TASKCMARKER"),
                "the reflowed rows are what the client reads until the app's \
                 own repaint lands, and if it never lands: {payload:?}"
            );
            assert!(
                payload.find("\x1b[2J") < payload.find("TASKCMARKER"),
                "and they must sit behind the clear, never ahead of it: {payload:?}"
            );
            Frame::json(
                FrameKind::Request,
                0,
                3,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 3 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn an_alt_screen_attach_at_the_same_size_still_sends_the_full_snapshot() {
            // No size change, no reflow: the snapshot is the live screen, so
            // the full row dump still goes out (and carries the marker row).
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let state = test_state("altresame");
            let paths = state.paths.clone();
            let handle = thread::spawn(move || serve_client(server, state));
            let session_id = "muxloomd-terminal-altresame";
            launch_alt_screen_marker_session(&mut client, "altresame", session_id, "opencode")
                .unwrap();
            thread::sleep(Duration::from_millis(750));
            let payload = first_attach_payload(&mut client, session_id, 80, 24).unwrap();
            assert!(
                payload.starts_with("\x1b[?1049h"),
                "snapshot must enter the alt screen the child is on: {payload:?}"
            );
            assert!(
                payload.contains("TASKCMARKER"),
                "a same-size attach must send the full snapshot: {payload:?}"
            );
            Frame::json(
                FrameKind::Request,
                0,
                3,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 3 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn a_terminal_kind_attach_at_a_new_size_keeps_the_full_snapshot() {
            // A plain terminal has no post-SIGWINCH repaint to lean on, so even
            // when the pane changed size its attach must still deliver the full
            // snapshot (reflowed or not) — never the bare preamble, which would
            // leave its screen blank (the embedded-pty smoke scenario).
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let state = test_state("altterm");
            let paths = state.paths.clone();
            let handle = thread::spawn(move || serve_client(server, state));
            let session_id = "muxloomd-terminal-altterm";
            launch_alt_screen_marker_session(&mut client, "altterm", session_id, "terminal")
                .unwrap();
            thread::sleep(Duration::from_millis(750));
            let payload = first_attach_payload(&mut client, session_id, 100, 40).unwrap();
            assert!(
                payload.starts_with("\x1b[?1049h"),
                "snapshot must enter the alt screen the child is on: {payload:?}"
            );
            assert!(
                payload.contains("TASKCMARKER"),
                "a terminal-kind size-changed attach must keep the full snapshot: {payload:?}"
            );
            Frame::json(
                FrameKind::Request,
                0,
                3,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 3 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        fn queued_message(deliver: TalkDeliver) -> TalkQueued {
            TalkQueued {
                message_id: "msg-taskd".into(),
                session_id: "muxloomd-terminal-taskd".into(),
                body: "an envelope".into(),
                queued_at: 1_000,
                deliver,
                from: None,
                text: "hello".into(),
                channel: None,
                session_label: None,
                submit: true,
                require_live_output: false,
            }
        }

        #[test]
        fn a_freshly_typed_draft_holds_the_message_back() {
            // A box that changed moments ago is being typed into: appending our
            // message would fold it into somebody's live sentence.
            assert!(!stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Occupied,
                true,
                false,
                Some(DELIVER_STALE_DRAFT_MS - 1)
            ));
            // The very first sighting of a draft is never stale.
            assert!(!stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Occupied,
                true,
                false,
                Some(0)
            ));
        }

        #[test]
        fn a_stale_draft_releases_the_message() {
            // A draft that has not changed for the grace period is one nobody
            // is coming back to: deliver over it rather than holding to the
            // five-minute backstop.
            assert!(stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Occupied,
                true,
                false,
                Some(DELIVER_STALE_DRAFT_MS)
            ));
            assert!(stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Occupied,
                true,
                false,
                Some(DELIVER_STALE_DRAFT_MS + 5_000)
            ));
            // No box text could be read: treat it as not-yet-stale and let the
            // old patience rules keep owning it rather than guess.
            assert!(!stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Occupied,
                true,
                false,
                None
            ));
        }

        #[test]
        fn an_idle_session_releases_the_message_over_a_fresh_draft() {
            // The turn is over, so a waiting message no longer risks being read
            // mid-sentence: the draft's freshness stops mattering.
            assert!(stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Occupied,
                false,
                false,
                Some(0)
            ));
        }

        #[test]
        fn a_forced_message_skips_the_draft_wait_entirely() {
            // A `now` sender asked for it in regardless of state.
            assert!(stale_draft_due(
                &queued_message(TalkDeliver::Now),
                Composer::Occupied,
                true,
                false,
                Some(0)
            ));
            assert!(stale_draft_due(
                &queued_message(TalkDeliver::Now),
                Composer::Ready,
                true,
                false,
                Some(0)
            ));
        }

        #[test]
        fn the_when_idle_and_attention_gates_still_hold_over_a_stale_draft() {
            // A `when_idle` sender asked to wait out the turn, and a question
            // on screen is answered by whoever is there, not by a queued
            // message: neither is rescued by a stale draft.
            assert!(!stale_draft_due(
                &queued_message(TalkDeliver::WhenIdle),
                Composer::Occupied,
                true,
                false,
                Some(DELIVER_STALE_DRAFT_MS)
            ));
            assert!(!stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Occupied,
                true,
                true,
                Some(DELIVER_STALE_DRAFT_MS)
            ));
            // A ready or absent box has no draft to age: the old patience rules
            // own it.
            assert!(!stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Ready,
                true,
                false,
                Some(DELIVER_STALE_DRAFT_MS)
            ));
            assert!(!stale_draft_due(
                &queued_message(TalkDeliver::Auto),
                Composer::Absent,
                true,
                false,
                Some(DELIVER_STALE_DRAFT_MS)
            ));
        }

        #[test]
        fn a_session_held_on_a_question_is_told_about_rather_than_promised_delivery() {
            // The case that sent somebody looking: a session freshly launched
            // from a chat app came up on its own onboarding question, so it
            // shows no prompt box. `due` holds every message for as long as
            // that is true, which means the patience never runs out and the
            // wait ends thirty minutes later in a bounce. The answer has to
            // say that the sender is waiting on a person, and name what for.
            let held = queued_reason(Composer::Absent, true, Some("Security guide"));
            assert!(
                held.contains("waiting on a question (Security guide)"),
                "{held}"
            );
            assert!(held.contains("Answer the question"), "{held}");
            assert!(!held.contains("as soon as one appears"), "{held}");
            // Same answer whichever way the box is unavailable.
            assert_eq!(
                held,
                queued_reason(Composer::Occupied, true, Some("Security guide"))
            );
            // A question nobody could put a name to still gets the point across.
            let unnamed = queued_reason(Composer::Absent, true, None);
            assert!(unnamed.contains("waiting on a question, and"), "{unnamed}");

            // With no question up, the old answers stand: these really do
            // clear on their own, and saying so is not a false promise.
            let starting = queued_reason(Composer::Absent, false, None);
            assert!(starting.contains("as soon as one appears"), "{starting}");
            let drafting = queued_reason(Composer::Occupied, false, None);
            assert!(
                drafting.contains("as soon as the prompt clears"),
                "{drafting}"
            );
            // A ready box is typed into whether or not a question is up, so
            // reaching the reason with one means a `when_idle` sender mid-turn.
            let mid_turn = queued_reason(Composer::Ready, true, Some("Security guide"));
            assert!(mid_turn.contains("goes in when it finishes"), "{mid_turn}");
            assert_eq!(mid_turn, queued_reason(Composer::Ready, false, None));
        }

        #[test]
        fn composer_text_reads_only_the_opencode_draft() {
            // The draft rows only: the model status line against the box bottom
            // belongs to the app, not to the sender, and must not be read as
            // draft text. The shapes below are the real 1.18.23 box: an input
            // row, an empty row, then the wrapping status line under the border.
            let screen = "┃ a stale draft\n┃\n┃ Build · m\n╹▀▀▀▀▀▀▀\n";
            assert_eq!(
                composer_text(AgentKind::OpenCode, screen).as_deref(),
                Some("a stale draft")
            );
            let idle = "┃ Ask anything...\n┃\n┃ Build · m\n╹▀▀▀▀▀▀▀\n";
            assert_eq!(
                composer_text(AgentKind::OpenCode, idle).as_deref(),
                Some("")
            );
            assert_eq!(
                composer_text(AgentKind::OpenCode, "just some transcript\n"),
                None
            );
        }

        /// Launch a child that draws an opencode-shaped composer box holding a
        /// draft, then idles — a user who typed and walked away.
        fn launch_stale_draft_session(
            client: &mut UnixStream,
            label: &str,
            session_id: &str,
        ) -> Result<(), Box<dyn std::error::Error>> {
            Frame::json(
                FrameKind::Request,
                0,
                1,
                &DaemonRequest::Launch {
                    session_id: session_id.into(),
                    kind: "opencode".into(),
                    path: "/tmp".into(),
                    label: label.into(),
                    temporary: false,
                    executable: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        // The real 1.18.23 box: an input row, an empty row,
                        // then the wrapping status line under the border.
                        "printf '\\033[2J\\033[H┃ a stale draft\\n┃\\n┃ Build · m\\n╹▀▀▀▀▀▀▀\\n'; \
                         while :; do sleep 0.1; done"
                            .into(),
                    ],
                    environment: vec![],
                    created_at: 1,
                    columns: 80,
                    rows: 24,
                    parent: None,
                    powers: None,
                    initial_prompt: None,
                    first_prompt: None,
                    profile: None,
                },
            )?
            .write_to(client)?;
            loop {
                let frame = Frame::read_from(client)?.unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 1 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Launched { .. }
                    ));
                    return Ok(());
                }
            }
        }

        #[test]
        fn the_draft_age_clock_ages_an_unchanged_draft_from_its_first_sighting() {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let state = test_state("draftage");
            let paths = state.paths.clone();
            let client_state = Arc::clone(&state);
            let handle = thread::spawn(move || serve_client(server, client_state));
            let session_id = "muxloomd-terminal-draftage";
            launch_stale_draft_session(&mut client, "draftage", session_id).unwrap();
            // Let the child draw the box.
            thread::sleep(Duration::from_millis(750));
            let session = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(session_id)
                .cloned()
                .expect("the launched session");
            let t0 = 1_000_000u64;
            assert_eq!(
                draft_age_ms(&session, &AgentKind::OpenCode, t0),
                Some(0),
                "the first sighting of the draft is age zero"
            );
            assert_eq!(
                draft_age_ms(&session, &AgentKind::OpenCode, t0 + 16_000),
                Some(16_000),
                "an unchanged draft ages up without resetting"
            );
            Frame::json(
                FrameKind::Request,
                0,
                3,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 3 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn an_attach_delivers_the_snapshot_without_replaying_history() {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let state = test_state("noseed");
            let paths = state.paths.clone();
            let handle = thread::spawn(move || serve_client(server, state));
            let session_id = "muxloomd-terminal-noseed";
            Frame::json(
                FrameKind::Request,
                0,
                1,
                &DaemonRequest::Launch {
                    session_id: session_id.into(),
                    kind: "terminal".into(),
                    path: "/tmp".into(),
                    label: "noseed".into(),
                    temporary: false,
                    executable: "/bin/cat".into(),
                    args: vec![],
                    environment: vec![],
                    created_at: 1,
                    columns: 80,
                    rows: 24,
                    parent: None,
                    powers: None,
                    initial_prompt: None,
                    first_prompt: None,
                    profile: None,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 1 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Launched { .. }
                    ));
                    break;
                }
            }

            // Give the session a log an old attach would have spent a long time
            // rendering, with a marker in every line so a leak is unmistakable.
            let history = paths.history.join(format!("{session_id}.ansi"));
            let mut log = String::new();
            for index in 0..4000 {
                log.push_str(&format!("history line {index} SEEDMARKER\n"));
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&history)
                .unwrap();
            file.write_all(log.as_bytes()).unwrap();

            Frame::json(
                FrameKind::OpenStream,
                stream::PTY_BASE,
                2,
                &OpenStream::Pty {
                    session_id: session_id.into(),
                    columns: 80,
                    rows: 24,
                    scrollback_rows: 2000,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();

            // An idle session emits no live output, so the first data frame on
            // the stream is exactly what attach chose to send: the live
            // snapshot, with the seeded history nowhere in it.
            let mut first: Option<Vec<u8>> = None;
            for _ in 0..64 {
                let Some(frame) = Frame::read_from(&mut client).unwrap_or(None) else {
                    break;
                };
                if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE {
                    first = Some(frame.decoded_payload().unwrap().to_vec());
                    break;
                }
            }
            let first = first.expect("attach sends no data at all");
            let text = String::from_utf8_lossy(&first);
            assert!(
                text.starts_with("\x1b[?1049l") || text.starts_with("\x1b[?1049h"),
                "attach must send the screen snapshot first, got: {text:?}"
            );
            assert!(
                !text.contains("SEEDMARKER"),
                "attach must not replay the session's history: {text:?}"
            );

            Frame::json(
                FrameKind::Request,
                0,
                3,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 3 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn a_same_size_attach_does_not_resignal_the_child() {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let state = test_state("noresize");
            let paths = state.paths.clone();
            let handle = thread::spawn(move || serve_client(server, state));
            let session_id = "muxloomd-terminal-noresize";
            Frame::json(
                FrameKind::Request,
                0,
                1,
                &DaemonRequest::Launch {
                    session_id: session_id.into(),
                    kind: "terminal".into(),
                    path: "/tmp".into(),
                    label: "noresize".into(),
                    temporary: false,
                    executable: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "trap 'printf WINCHMARKER' WINCH; while :; do sleep 0.1; done".into(),
                    ],
                    environment: vec![],
                    created_at: 1,
                    columns: 80,
                    rows: 24,
                    parent: None,
                    powers: None,
                    initial_prompt: None,
                    first_prompt: None,
                    profile: None,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 1 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Launched { .. }
                    ));
                    break;
                }
            }

            // Attach at the size the session already has: the daemon must not
            // resend a RESIZE, which a full-screen TUI would read as a reason
            // to reflow its whole screen.
            Frame::json(
                FrameKind::OpenStream,
                stream::PTY_BASE,
                2,
                &OpenStream::Pty {
                    session_id: session_id.into(),
                    columns: 80,
                    rows: 24,
                    scrollback_rows: 0,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::OpenStream {
                    break;
                }
            }

            // An idle child is quiet: whatever the attach just sent, the child
            // must not answer it. Read until the stream goes quiet (a timed-out
            // read) and check the trap's marker never made it out.
            let mut after_attach = Vec::new();
            let deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < deadline {
                match Frame::read_from(&mut client) {
                    Ok(Some(frame))
                        if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE =>
                    {
                        after_attach.extend_from_slice(&frame.decoded_payload().unwrap());
                    }
                    _ => break,
                }
            }
            let after_attach = String::from_utf8_lossy(&after_attach);
            assert!(
                !after_attach.contains("WINCHMARKER"),
                "a same-size attach re-signalled the child: {after_attach:?}"
            );

            // A real size change must still reach the child.
            Frame::json(
                FrameKind::Request,
                0,
                3,
                &DaemonRequest::Resize {
                    session_id: session_id.into(),
                    columns: 100,
                    rows: 24,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            let mut after_resize = String::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !after_resize.contains("WINCHMARKER") && Instant::now() < deadline {
                if let Ok(Some(frame)) = Frame::read_from(&mut client) {
                    if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE {
                        after_resize
                            .push_str(&String::from_utf8_lossy(&frame.decoded_payload().unwrap()));
                    }
                }
            }
            assert!(
                after_resize.contains("WINCHMARKER"),
                "a genuine resize must still reach the child: {after_resize:?}"
            );

            Frame::json(
                FrameKind::Request,
                0,
                4,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 4 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn multi_attach_preserves_active_pty_geometry_syncs_viewers_and_prevents_duplicate_chunks()
        {
            let state = test_state("multiattach");
            let paths = state.paths.clone();
            let session_id = "muxloomd-agy-multiattach";
            let session = launch_session(
                &state,
                session_id.into(),
                "agy".into(),
                "/tmp".into(),
                "multiattach".into(),
                false,
                "/bin/cat".into(),
                vec![],
                vec![],
                1,
                110,
                36,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            session.record_output(b"\x1b]0;Agy Working\x07\x1b[?1049h\x1b[1;1HHEADER-110");

            // Viewer A attaches first at 110x36.
            let (mut client_a, server_a) = UnixStream::pair().unwrap();
            client_a
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let state_a = Arc::clone(&state);
            let handle_a = thread::spawn(move || serve_client(server_a, state_a));
            let snap_a = first_attach_payload(&mut client_a, session_id, 110, 36).unwrap();
            assert!(snap_a.contains("\x1b]1337;MuxloomSize=110x36\x07"));
            assert!(snap_a.contains("HEADER-110"));
            assert_eq!(session.columns.load(Ordering::Relaxed), 110);
            assert_eq!(session.rows.load(Ordering::Relaxed), 36);

            // Simulate the `record_output` -> `OpenStream::Pty` -> `broadcast` race:
            // `record_output` runs BEFORE Viewer B opens its stream, and `broadcast`
            // with that `seq` runs AFTER Viewer B registers. Viewer B MUST NOT get
            // `"ONCE-ONLY"` twice!
            let raced_seq = session.record_output(b"\r\nONCE-ONLY");

            // Viewer B passively attaches at 50x18 while Viewer A owns 110x36.
            let (mut client_b, server_b) = UnixStream::pair().unwrap();
            client_b
                .set_read_timeout(Some(Duration::from_millis(400)))
                .unwrap();
            let state_b = Arc::clone(&state);
            let handle_b = thread::spawn(move || serve_client(server_b, state_b));
            let snap_b = first_attach_payload(&mut client_b, session_id, 50, 18).unwrap();

            // 1. Passive Viewer B did NOT yank Viewer A's 110x36 PTY size, and
            //    received 110x36 + window title in its snapshot!
            assert_eq!(session.columns.load(Ordering::Relaxed), 110);
            assert_eq!(session.rows.load(Ordering::Relaxed), 36);
            assert!(
                snap_b.contains("\x1b]1337;MuxloomSize=110x36\x07"),
                "passive second viewer must learn the active 110x36 PTY size: {snap_b:?}"
            );
            assert!(
                snap_b.contains("\x1b]0;Agy Working\x07"),
                "late-joining viewer must receive the current window title: {snap_b:?}"
            );
            assert_eq!(snap_b.matches("ONCE-ONLY").count(), 1, "{snap_b:?}");

            // Now fire the delayed `broadcast(raced_seq, ...)` from before Viewer B attached:
            // Viewer A gets it once; Viewer B must skip it (`raced_seq <= after_seq`)!
            session.broadcast(raced_seq, b"\r\nONCE-ONLY");
            let mut extra_b = String::new();
            while let Ok(Some(frame)) = Frame::read_from(&mut client_b) {
                if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE {
                    extra_b.push_str(&String::from_utf8_lossy(&frame.decoded_payload().unwrap()));
                }
            }
            assert!(
                !extra_b.contains("ONCE-ONLY"),
                "sequence gate must prevent duplicate post-snapshot broadcast on Viewer B: {extra_b:?}"
            );

            // 2. Passive focus-out `\x1b[O` from Viewer B must NOT steal PTY geometry!
            Frame::data(stream::PTY_BASE, 0, b"\x1b[O", false)
                .write_to(&mut client_b)
                .unwrap();
            thread::sleep(Duration::from_millis(50));
            assert_eq!(session.columns.load(Ordering::Relaxed), 110);
            assert_eq!(session.rows.load(Ordering::Relaxed), 36);

            // 3. Viewer B types real input -> PTY promotes to Viewer B's 50x18 and
            //    broadcasts `OSC 1337;MuxloomSize=50x18` to Viewer A!
            Frame::data(stream::PTY_BASE, 0, b"hi\r", false)
                .write_to(&mut client_b)
                .unwrap();
            let mut stream_a = String::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !stream_a.contains("\x1b]1337;MuxloomSize=50x18\x07")
            {
                if let Ok(Some(frame)) = Frame::read_from(&mut client_a)
                    && frame.kind == FrameKind::Data
                    && frame.stream_id == stream::PTY_BASE
                {
                    stream_a.push_str(&String::from_utf8_lossy(&frame.decoded_payload().unwrap()));
                }
            }
            assert_eq!(session.columns.load(Ordering::Relaxed), 50);
            assert_eq!(session.rows.load(Ordering::Relaxed), 18);
            assert!(
                stream_a.contains("\x1b]1337;MuxloomSize=50x18\x07"),
                "Viewer A must receive in-band 50x18 size notification: {stream_a:?}"
            );

            // 4. Viewer B closes its stream -> daemon automatically restores PTY
            //    back to Viewer A's 110x36 and broadcasts `OSC 1337;MuxloomSize=110x36`!
            Frame::new(FrameKind::CloseStream, stream::PTY_BASE, 0, Vec::new())
                .write_to(&mut client_b)
                .unwrap();
            let mut restored_a = String::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline
                && !restored_a.contains("\x1b]1337;MuxloomSize=110x36\x07")
            {
                if let Ok(Some(frame)) = Frame::read_from(&mut client_a)
                    && frame.kind == FrameKind::Data
                    && frame.stream_id == stream::PTY_BASE
                {
                    restored_a
                        .push_str(&String::from_utf8_lossy(&frame.decoded_payload().unwrap()));
                }
            }
            assert_eq!(session.columns.load(Ordering::Relaxed), 110);
            assert_eq!(session.rows.load(Ordering::Relaxed), 36);
            assert!(
                restored_a.contains("\x1b]1337;MuxloomSize=110x36\x07"),
                "Viewer A must be restored to 110x36 when Viewer B disconnects: {restored_a:?}"
            );

            session.stop().unwrap();
            drop(client_b);
            drop(client_a);
            handle_b.join().unwrap().unwrap();
            handle_a.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        /// Launch an alt-screen child that draws a marker row, prints
        /// WINCHMARKER on every SIGWINCH, then idles.
        fn launch_alt_screen_winch_session(
            client: &mut UnixStream,
            label: &str,
            session_id: &str,
            kind: &str,
        ) -> Result<(), Box<dyn std::error::Error>> {
            Frame::json(
                FrameKind::Request,
                0,
                1,
                &DaemonRequest::Launch {
                    session_id: session_id.into(),
                    kind: kind.into(),
                    path: "/tmp".into(),
                    label: label.into(),
                    temporary: false,
                    executable: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "printf '\\033[?1049h'; printf 'TASKCMARKER\\n'; \
                         trap 'printf WINCHMARKER' WINCH; while :; do sleep 0.1; done"
                            .into(),
                    ],
                    environment: vec![],
                    created_at: 1,
                    columns: 80,
                    rows: 24,
                    parent: None,
                    powers: None,
                    initial_prompt: None,
                    first_prompt: None,
                    profile: None,
                },
            )?
            .write_to(client)?;
            loop {
                let frame = Frame::read_from(client)?.unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 1 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Launched { .. }
                    ));
                    return Ok(());
                }
            }
        }

        #[test]
        fn an_adopted_alt_screen_session_forces_a_repaint_on_a_same_size_attach() {
            // Adoption rebuilds the screen from a bounded tail of history: for
            // a differential-rendering TUI that is a partial frame. The first
            // attach forces the child to repaint over it — sending preamble,
            // snapshot, then the nudge — even though the size did not change.
            // The partial frame is shipped rather than withheld because the
            // nudge is not a promise: this child traps WINCH and answers, but
            // an app that only compares the size it is given against the size
            // it holds sees no change across an out-and-back resize and
            // redraws nothing, and withholding left that client on a screen
            // the preamble had just cleared. What must hold is the order:
            // the stale frame goes out behind the clear and ahead of every
            // live byte, so a repaint can only ever paint over it.
            let state = test_state("adoptwinch");
            let paths = state.paths.clone();
            let session_id = "muxloomd-opencode-adoptwinch";
            let launched = launch_session(
                &state,
                session_id.into(),
                "opencode".into(),
                "/tmp".into(),
                "adoptwinch".into(),
                false,
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf '\\033[?1049h'; printf 'WINCHSCREEN\\n'; \
                     trap 'printf WINCHMARKER' WINCH; while :; do sleep 0.1; done"
                        .into(),
                ],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // Let the child paint, so the tail the next generation replays
            // holds its screen.
            thread::sleep(Duration::from_millis(750));
            // A session this daemon spawned itself is never marked rebuilt.
            assert!(!launched.screen_rebuilt.load(Ordering::Relaxed));
            // The old generation drains and dies; the child's keeper survives.
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            adopt_keeper_sessions(&restarted);
            let adopted = daemon_session(&restarted, session_id)
                .expect("a live keeper session must be adopted, not archived");
            // Adoption rebuilt its screen from the history tail, so its first
            // attach is told to force a repaint.
            assert!(adopted.screen_rebuilt.load(Ordering::Relaxed));

            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let serve = Arc::clone(&restarted);
            let handle = thread::spawn(move || serve_client(server, serve));
            // Attach at the size the session already has: no reflow happened,
            // so only the rebuilt flag can justify the repaint path.
            Frame::json(
                FrameKind::OpenStream,
                stream::PTY_BASE,
                1,
                &OpenStream::Pty {
                    session_id: session_id.into(),
                    columns: 80,
                    rows: 24,
                    scrollback_rows: 0,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            // Judge a window, not the first frame: the child's repaint arrives
            // as live broadcast, so read until the whole exchange is in. The
            // preamble must be in it, the rebuilt snapshot must sit behind the
            // clear, and the child must have felt the nudge.
            let mut window = String::new();
            let mut first_data: Option<String> = None;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline
                && !(window.contains("\x1b[?1049h") && window.contains("WINCHMARKER"))
            {
                match Frame::read_from(&mut client) {
                    Ok(Some(frame))
                        if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE =>
                    {
                        let payload =
                            String::from_utf8_lossy(&frame.decoded_payload().unwrap()).into_owned();
                        first_data.get_or_insert_with(|| payload.clone());
                        window.push_str(&payload);
                    }
                    // The stream-open ack (and other housekeeping) comes first.
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            assert!(
                window.contains("\x1b[?1049h"),
                "a rebuilt same-size attach must send the preamble: {window:?}"
            );
            assert!(
                window.contains("\x1b[2J"),
                "the preamble must clear the screen: {window:?}"
            );
            assert!(
                window.contains("WINCHSCREEN"),
                "the rebuilt frame is what the client reads until the repaint \
                 lands, and if it never lands: {window:?}"
            );
            assert!(
                window.contains("WINCHMARKER"),
                "the repaint nudge must SIGWINCH the child: {window:?}"
            );
            assert!(
                window.find("\x1b[2J") < window.find("WINCHSCREEN")
                    && window.find("WINCHSCREEN") < window.find("WINCHMARKER"),
                "clear, then the rebuilt frame, then the repaint over it: \
                 a stale frame written after live output would overwrite the \
                 good screen with the old one: {window:?}"
            );
            // And the order is the contract, not just the presence: the
            // preamble is the first payload out - the broadcast gate opens
            // only behind the clear - and the child's repaint lands after it.
            // A live frame erased by a clear that follows it is the blank-pane
            // bug this ordering exists to prevent.
            let first_data = first_data.expect("the attach sends a payload");
            assert!(
                first_data.starts_with("\x1b[?1049h") && first_data.contains("\x1b[2J"),
                "the snapshot opens the stream, preamble first: {first_data:?}"
            );
            assert!(
                window.find("\x1b[2J") < window.find("WINCHMARKER"),
                "every repaint must follow the clear: {window:?}"
            );
            // ...and the PTY ends at exactly the attach size.
            assert_eq!(adopted.columns.load(Ordering::Relaxed), 80);
            assert_eq!(adopted.rows.load(Ordering::Relaxed), 24);
            // The flag is consumed: the next attach is an ordinary one.
            assert!(!adopted.screen_rebuilt.load(Ordering::Relaxed));

            Frame::json(
                FrameKind::Request,
                0,
                2,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 2 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn an_adopted_alt_screen_attach_still_shows_a_child_that_ignores_the_nudge() {
            // The nudge is a bet, and this is the child that does not take it:
            // no WINCH trap at all, which is how an app behaves when it
            // compares the size it is handed against the size it holds and
            // finds an out-and-back resize ended where it started. Nothing is
            // ever broadcast on this stream. Whatever the attach itself wrote
            // is the whole of what the person sees, so it has to be the
            // screen - sending only the preamble left them looking at its
            // clear, a solid-colour pane recoverable only by dragging the
            // window to force a real resize.
            let state = test_state("adoptquiet");
            let paths = state.paths.clone();
            let session_id = "muxloomd-opencode-adoptquiet";
            let launched = launch_session(
                &state,
                session_id.into(),
                "opencode".into(),
                "/tmp".into(),
                "adoptquiet".into(),
                false,
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf '\\033[?1049h'; printf 'QUIETSCREEN\\n'; \
                     while :; do sleep 0.1; done"
                        .into(),
                ],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            thread::sleep(Duration::from_millis(750));
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            adopt_keeper_sessions(&restarted);
            let adopted = daemon_session(&restarted, session_id)
                .expect("a live keeper session must be adopted, not archived");
            assert!(adopted.screen_rebuilt.load(Ordering::Relaxed));

            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let serve = Arc::clone(&restarted);
            let handle = thread::spawn(move || serve_client(server, serve));
            Frame::json(
                FrameKind::OpenStream,
                stream::PTY_BASE,
                1,
                &OpenStream::Pty {
                    session_id: session_id.into(),
                    columns: 80,
                    rows: 24,
                    scrollback_rows: 0,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            // Read until the child has had every chance to answer the nudge and
            // has not: the read timeout ends this, and what accumulated is
            // everything the client will ever get.
            let mut window = String::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                match Frame::read_from(&mut client) {
                    Ok(Some(frame))
                        if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE =>
                    {
                        window
                            .push_str(&String::from_utf8_lossy(&frame.decoded_payload().unwrap()));
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            assert!(
                window.contains("\x1b[?1049h") && window.contains("\x1b[2J"),
                "the alt-buffer preamble still opens the stream: {window:?}"
            );
            assert!(
                window.contains("QUIETSCREEN"),
                "a child that ignores the nudge must still leave the client a \
                 screen to read, not the preamble's bare clear: {window:?}"
            );
            assert!(!adopted.screen_rebuilt.load(Ordering::Relaxed));

            Frame::json(
                FrameKind::Request,
                0,
                2,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 2 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn an_adopted_alt_screen_with_a_deep_tail_still_forces_a_repaint_on_a_same_size_attach() {
            // The real-world adoption: by the time a daemon hands over, a
            // redraw-heavy alt-screen agent has produced far more history than
            // the RECENT_OUTPUT_LIMIT adoption tail replays, and it entered the
            // alt buffer once at the very start - long before that tail. So the
            // rebuilt mirror ends on the *primary* screen even though the running
            // child is genuinely on alt. The old gate keyed the force-repaint on
            // the mirror's alt flag, so this attach shipped the stale primary
            // snapshot, cleared screen_rebuilt, and left the alt UI blank; seen
            // by the user as "opencode 终端切回后 UI 未完整渲染". It must instead
            // force a repaint: preamble first, then a resize nudge the child
            // actually feels, so its own SIGWINCH repaint restores the alt screen.
            //
            // To reproduce, the child enters alt then writes >RECENT_OUTPUT_LIMIT
            // of filler, so the adopted (bounded) tail contains no alt entry and
            // the parser rebuilds primary.
            let state = test_state("adoptdeepalt");
            let paths = state.paths.clone();
            let session_id = "muxloomd-opencode-adoptdeepalt";
            let launched = launch_session(
                &state,
                session_id.into(),
                "opencode".into(),
                "/tmp".into(),
                "adoptdeepalt".into(),
                false,
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf '\\033[?1049h'; printf 'ALTSCREENMARKER\\n'; \
                     head -c 3145728 /dev/zero | tr '\\0' x; \
                     trap 'printf WINCHMARKER' WINCH; while :; do sleep 0.1; done"
                        .into(),
                ],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            // Give the child time to enter alt and flush >2 MiB to history.
            thread::sleep(Duration::from_secs(3));
            assert!(
                !launched.screen_rebuilt.load(Ordering::Relaxed),
                "a self-launched session is never rebuilt"
            );
            // The old generation drains and dies; the child's keeper survives.
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            adopt_keeper_sessions(&restarted);
            let adopted = daemon_session(&restarted, session_id)
                .expect("a live keeper session must be adopted, not archived");
            assert!(
                adopted.screen_rebuilt.load(Ordering::Relaxed),
                "adoption rebuilds from a bounded tail and must mark the screen rebuilt"
            );
            // Prefix mode scanning recovers `\x1b[?1049h` from byte 0 even though
            // the 2 MiB replay tail opened long after it, while `screen_rebuilt`
            // still demands a SIGWINCH repaint for the partial differential frame.
            {
                let screen = adopted
                    .screen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                assert!(
                    screen.screen().alternate_screen(),
                    "prefix mode scanning must preserve alternate_screen() across a >2 MiB adoption tail"
                );
            }

            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let serve = Arc::clone(&restarted);
            let handle = thread::spawn(move || serve_client(server, serve));
            // Same-size attach: no reflow, so only the rebuilt flag can justify
            // the repaint path - and it must, because the mirror is inadequate.
            Frame::json(
                FrameKind::OpenStream,
                stream::PTY_BASE,
                1,
                &OpenStream::Pty {
                    session_id: session_id.into(),
                    columns: 80,
                    rows: 24,
                    scrollback_rows: 0,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            let mut window = String::new();
            let mut first_data: Option<String> = None;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !window.contains("WINCHMARKER") {
                match Frame::read_from(&mut client) {
                    Ok(Some(frame))
                        if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE =>
                    {
                        let payload =
                            String::from_utf8_lossy(&frame.decoded_payload().unwrap()).into_owned();
                        first_data.get_or_insert_with(|| payload.clone());
                        window.push_str(&payload);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            // The force path — not the stale snapshot — ran: the child was nudged,
            // so it physically received SIGWINCH. The old gate (keyed on the
            // primary-reading mirror) never ran this, which is the regression.
            assert!(
                window.contains("WINCHMARKER"),
                "an adopted alt-screen with a deep tail must be nudged into repainting \
                 even though its rebuilt mirror reads primary: {window:?}"
            );
            let first_data = first_data.expect("the attach sends a payload");
            assert!(
                first_data.starts_with("\x1b[?1049h") && first_data.contains("\x1b[2J"),
                "the force path opens the stream on the preserved alternate screen (?1049h + clear): {first_data:?}"
            );
            // The flag is consumed only because a real repaint was demanded.
            assert!(!adopted.screen_rebuilt.load(Ordering::Relaxed));

            Frame::json(
                FrameKind::Request,
                0,
                2,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 2 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn a_same_size_attach_to_a_fresh_alt_screen_tui_keeps_the_snapshot_and_no_winch() {
            // A session this daemon spawned itself has a live, complete screen:
            // a same-size attach ships the full snapshot (the marker row is in
            // it) and must not re-signal the child — no SIGWINCH.
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let state = test_state("freshwinch");
            let paths = state.paths.clone();
            let handle = thread::spawn(move || serve_client(server, state));
            let session_id = "muxloomd-opencode-freshwinch";
            launch_alt_screen_winch_session(&mut client, "freshwinch", session_id, "opencode")
                .unwrap();
            thread::sleep(Duration::from_millis(750));
            let payload = first_attach_payload(&mut client, session_id, 80, 24).unwrap();
            assert!(
                payload.starts_with("\x1b[?1049h"),
                "snapshot must enter the alt screen the child is on: {payload:?}"
            );
            assert!(
                payload.contains("TASKCMARKER"),
                "a fresh same-size attach must keep the full snapshot: {payload:?}"
            );
            // No repaint nudge went out: the child never saw a resize.
            let mut window = String::new();
            let deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < deadline {
                match Frame::read_from(&mut client) {
                    Ok(Some(frame))
                        if frame.kind == FrameKind::Data && frame.stream_id == stream::PTY_BASE =>
                    {
                        window
                            .push_str(&String::from_utf8_lossy(&frame.decoded_payload().unwrap()));
                    }
                    // The stream-open ack (and other housekeeping) comes first.
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            assert!(
                !window.contains("WINCHMARKER"),
                "a fresh same-size attach must not re-SIGWINCH the child: {window:?}"
            );
            Frame::json(
                FrameKind::Request,
                0,
                3,
                &DaemonRequest::Archive {
                    session_id: session_id.into(),
                    keep_fleet: false,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 3 {
                    assert_eq!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Ack
                    );
                    break;
                }
            }
            drop(client);
            handle.join().unwrap().unwrap();
            discard_root(paths.root);
        }

        #[test]
        fn tcp_stream_forwards_bytes_over_the_existing_daemon_connection() {
            use std::net::TcpListener;

            let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let upstream_port = upstream.local_addr().unwrap().port();
            let upstream_handle = thread::spawn(move || {
                let (mut socket, _) = upstream.accept().unwrap();
                let mut request = [0_u8; 4];
                socket.read_exact(&mut request).unwrap();
                assert_eq!(&request, b"ping");
                socket.write_all(b"pong").unwrap();
            });

            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let state = test_state("tcp-forward");
            let root = state.paths.root.clone();
            let daemon_handle = thread::spawn(move || serve_client(server, state));
            let stream_id = stream::MEDIA_BASE + 7;
            Frame::json(
                FrameKind::OpenStream,
                stream_id,
                0,
                &OpenStream::Tcp {
                    host: "127.0.0.1".into(),
                    port: upstream_port,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::OpenStream && frame.stream_id == stream_id {
                    break;
                }
            }
            Frame::data(stream_id, 0, b"ping", false)
                .write_to(&mut client)
                .unwrap();
            let mut response = Vec::new();
            while response.len() < 4 {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Data && frame.stream_id == stream_id {
                    let payload = frame.decoded_payload().unwrap();
                    response.extend_from_slice(&payload);
                    Frame::window_update(stream_id, payload.len() as u32)
                        .write_to(&mut client)
                        .unwrap();
                }
            }
            assert_eq!(response, b"pong");
            Frame::new(FrameKind::CloseStream, stream_id, 0, vec![])
                .write_to(&mut client)
                .unwrap();
            upstream_handle.join().unwrap();

            let refused_stream = stream_id + 1;
            Frame::json(
                FrameKind::OpenStream,
                refused_stream,
                0,
                &OpenStream::Tcp {
                    host: "127.0.0.1".into(),
                    port: upstream_port,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Error && frame.stream_id == refused_stream {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Error { message } if message.contains("cannot connect")
                    ));
                    break;
                }
            }
            Frame::json(FrameKind::Request, 0, 99, &DaemonRequest::Ping)
                .unwrap()
                .write_to(&mut client)
                .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 99 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Pong { .. }
                    ));
                    break;
                }
            }
            drop(client);
            daemon_handle.join().unwrap().unwrap();
            discard_root(root);
        }

        fn hello_frame(capabilities: &[&str]) -> Frame {
            Frame::json(
                FrameKind::Response,
                0,
                1,
                &DaemonResponse::Hello {
                    daemon_version: "0.3.0".into(),
                    protocol_version: PROTOCOL_VERSION,
                    pid: 4321,
                    capabilities: capabilities.iter().map(|it| (*it).to_string()).collect(),
                    daemon_generation: "0.3.0:protocol-1:abc:7:1-1".into(),
                },
            )
            .unwrap()
        }

        fn hello_capabilities(frame: &Frame) -> Vec<String> {
            match frame.decode_json::<DaemonResponse>().unwrap() {
                DaemonResponse::Hello { capabilities, .. } => capabilities,
                other => panic!("expected a hello, got {other:?}"),
            }
        }

        #[test]
        fn a_bridge_claims_forwarding_only_for_a_daemon_that_lacks_it() {
            // A daemon old enough to predate forwarding: the bridge adds the
            // capabilities it will serve itself, so the client stops reporting
            // forwarding unavailable against a daemon it cannot replace.
            let forwarding = BridgeForwarding::default();
            assert_eq!(forwarding.mode(), BridgeMode::Negotiating);
            let supplemented =
                negotiate_bridge_capabilities(hello_frame(&["files-v1"]), &forwarding);
            assert_eq!(forwarding.mode(), BridgeMode::Forwarding);
            assert_eq!(
                hello_capabilities(&supplemented),
                ["files-v1", FORWARD_CAPABILITY, LISTENERS_CAPABILITY]
            );

            // A daemon that serves forwarding itself is left entirely alone,
            // and the bridge goes back to pumping bytes it never inspects.
            let forwarding = BridgeForwarding::default();
            let original = hello_frame(&["files-v1", FORWARD_CAPABILITY, LISTENERS_CAPABILITY]);
            let passed = negotiate_bridge_capabilities(original.clone(), &forwarding);
            assert_eq!(forwarding.mode(), BridgeMode::Passthrough);
            assert_eq!(passed.payload, original.payload);
        }

        #[test]
        fn a_bridge_serves_the_tcp_forwarding_its_daemon_predates() {
            use std::net::TcpListener;

            let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let upstream_port = upstream.local_addr().unwrap().port();
            let upstream_handle = thread::spawn(move || {
                let (mut socket, _) = upstream.accept().unwrap();
                let mut request = [0_u8; 4];
                socket.read_exact(&mut request).unwrap();
                assert_eq!(&request, b"ping");
                socket.write_all(b"pong").unwrap();
            });

            let forwarding = Arc::new(BridgeForwarding::default());
            negotiate_bridge_capabilities(hello_frame(&["files-v1"]), &forwarding);
            let client = Arc::new(Mutex::new(Vec::<u8>::new()));
            let stream_id = stream::MEDIA_BASE + 11;
            let mut inbound = Vec::new();
            Frame::json(
                FrameKind::OpenStream,
                stream_id,
                0,
                &OpenStream::Tcp {
                    host: "127.0.0.1".into(),
                    port: upstream_port,
                },
            )
            .unwrap()
            .write_to(&mut inbound)
            .unwrap();
            Frame::data(stream_id, 0, b"ping", false)
                .write_to(&mut inbound)
                .unwrap();
            Frame::json(FrameKind::Request, 0, 41, &DaemonRequest::ListTcpListeners)
                .unwrap()
                .write_to(&mut inbound)
                .unwrap();
            // Everything forwarding does not own still belongs to the daemon.
            Frame::json(FrameKind::Request, 0, 42, &DaemonRequest::Ping)
                .unwrap()
                .write_to(&mut inbound)
                .unwrap();

            let mut daemon = Vec::new();
            pump_client_frames(&mut inbound.as_slice(), &mut daemon, &forwarding, &client).unwrap();

            let mut daemon = daemon.as_slice();
            let passed = Frame::read_from(&mut daemon).unwrap().unwrap();
            assert_eq!(passed.request_id, 42);
            assert!(Frame::read_from(&mut daemon).unwrap().is_none());

            // The upstream reply arrives on the socket thread, so the frames
            // the bridge wrote are read back until the echo shows up.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut opened = false;
            let mut listeners = false;
            let mut echoed = Vec::new();
            while echoed != b"pong" {
                assert!(Instant::now() < deadline, "the bridge never echoed");
                let written = client
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                let mut written = written.as_slice();
                opened = false;
                listeners = false;
                echoed.clear();
                while let Some(frame) = Frame::read_from(&mut written).unwrap() {
                    match frame.kind {
                        FrameKind::OpenStream if frame.stream_id == stream_id => opened = true,
                        FrameKind::Response if frame.request_id == 41 => listeners = true,
                        FrameKind::Data if frame.stream_id == stream_id => {
                            echoed.extend_from_slice(&frame.decoded_payload().unwrap());
                        }
                        _ => {}
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            assert!(opened, "the forwarded stream was never acknowledged");
            assert!(listeners, "the listener request was left for the daemon");
            upstream_handle.join().unwrap();
        }

        #[cfg(not(target_os = "linux"))]
        #[test]
        fn a_tcp_listener_scan_says_the_platform_is_unsupported_instead_of_none() {
            // macOS has no /proc/net/tcp, and answering with an empty list
            // made detection look like a machine with nothing listening. The
            // port-forward form draws its "no ports found" state from that, so
            // the companion has to refuse rather than pretend.
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let error = tcp_listener_ports()
                .expect_err("a non-Linux companion cannot scan a TCP listener table");
            assert!(
                error.to_string().contains("only supported on Linux"),
                "the refusal must name the platform limit: {error:#}"
            );
            drop(listener);
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_tcp_listener_scan_finds_a_bound_local_port() {
            use std::net::TcpListener;

            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            assert!(port >= 1024, "the listener must be reportable: {port}");
            let ports = tcp_listener_ports().unwrap();
            assert!(
                ports.contains(&port),
                "a bound listener on {port} must be detected: {ports:?}"
            );
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn linux_tcp_listener_parser_returns_only_unprivileged_listeners() {
            let table = "  sl  local_address rem_address   st\n\
                         0: 0100007F:0016 00000000:0000 0A\n\
                         1: 00000000:0BB8 00000000:0000 0A\n\
                         2: 00000000:1435 00000000:0000 01\n";
            let mut ports = BTreeSet::new();
            collect_linux_tcp_listeners(table, &mut ports);
            assert_eq!(ports.into_iter().collect::<Vec<_>>(), [3000]);
        }

        #[test]
        fn file_streams_are_compressed_flow_controlled_and_bidirectional() {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let state = test_state("files");
            let root = state.paths.root.clone();
            let source = root.join("source.bin");
            let source_bytes = vec![b'z'; 2 * 1024 * 1024];
            fs::write(&source, &source_bytes).unwrap();
            let handle = thread::spawn(move || serve_client(server, state));

            Frame::json(
                FrameKind::OpenStream,
                stream::FILE_BASE,
                30,
                &OpenStream::File {
                    path: source.to_string_lossy().into_owned(),
                    offset: 0,
                    length: None,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            let mut downloaded = Vec::new();
            let mut saw_compressed = false;
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                match frame.kind {
                    FrameKind::Data if frame.stream_id == stream::FILE_BASE => {
                        saw_compressed |= frame.flags != 0;
                        let payload = frame.decoded_payload().unwrap();
                        downloaded.extend_from_slice(&payload);
                        Frame::window_update(frame.stream_id, payload.len() as u32)
                            .write_to(&mut client)
                            .unwrap();
                    }
                    FrameKind::CloseStream if frame.stream_id == stream::FILE_BASE => break,
                    _ => {}
                }
            }
            assert!(saw_compressed);
            assert_eq!(downloaded, source_bytes);

            Frame::json(
                FrameKind::OpenStream,
                stream::FILE_BASE + 2,
                33,
                &OpenStream::Media {
                    path: source.to_string_lossy().into_owned(),
                    offset: 128,
                    length: Some(4096),
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            let mut media = Vec::new();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                match frame.kind {
                    FrameKind::Data if frame.stream_id == stream::FILE_BASE + 2 => {
                        assert_eq!(frame.flags, 0, "encoded media must not be recompressed");
                        let payload = frame.decoded_payload().unwrap();
                        media.extend_from_slice(&payload);
                        Frame::window_update(frame.stream_id, payload.len() as u32)
                            .write_to(&mut client)
                            .unwrap();
                    }
                    FrameKind::CloseStream if frame.stream_id == stream::FILE_BASE + 2 => break,
                    _ => {}
                }
            }
            assert_eq!(media, source_bytes[128..128 + 4096]);

            let destination = root.join("uploaded.txt");
            let upload = vec![b'u'; 128 * 1024];
            Frame::json(
                FrameKind::OpenStream,
                stream::FILE_BASE + 1,
                31,
                &OpenStream::Upload {
                    path: destination.to_string_lossy().into_owned(),
                    size: upload.len() as u64,
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            Frame::data(stream::FILE_BASE + 1, 0, &upload, true)
                .write_to(&mut client)
                .unwrap();
            Frame::new(FrameKind::CloseStream, stream::FILE_BASE + 1, 0, vec![])
                .write_to(&mut client)
                .unwrap();
            Frame::json(
                FrameKind::Request,
                0,
                32,
                &DaemonRequest::ListFiles {
                    path: root.to_string_lossy().into_owned(),
                },
            )
            .unwrap()
            .write_to(&mut client)
            .unwrap();
            loop {
                let frame = Frame::read_from(&mut client).unwrap().unwrap();
                if frame.kind == FrameKind::Response && frame.request_id == 32 {
                    assert!(matches!(
                        frame.decode_json::<DaemonResponse>().unwrap(),
                        DaemonResponse::Files { .. }
                    ));
                    break;
                }
            }
            assert_eq!(fs::read(destination).unwrap(), upload);

            let extensionless_image = root.join("image-data");
            fs::write(
                &extensionless_image,
                b"\x89PNG\r\n\x1a\nnot-a-complete-image",
            )
            .unwrap();
            assert_eq!(
                native_preview_file(extensionless_image.to_str().unwrap(), 1024)
                    .unwrap()
                    .kind,
                FilePreviewKind::Image
            );
            drop(client);
            handle.join().unwrap().unwrap();
        }

        #[test]
        fn set_label_renames_a_live_session_in_memory_and_on_disk() {
            let (client, server) = UnixStream::pair().unwrap();
            let state = test_state("setlabel-live");
            let paths = state.paths.clone();
            let writer = Arc::new(Mutex::new(server));
            let session_id = "muxloomd-terminal-setlabel";

            handle_request(
                &writer,
                &state,
                1,
                DaemonRequest::Launch {
                    session_id: session_id.into(),
                    kind: "terminal".into(),
                    path: "/tmp".into(),
                    label: "before rename".into(),
                    temporary: false,
                    executable: "/bin/cat".into(),
                    args: vec![],
                    environment: vec![],
                    created_at: 1,
                    columns: 80,
                    rows: 24,
                    parent: None,
                    powers: None,
                    initial_prompt: None,
                    first_prompt: None,
                    profile: None,
                },
            )
            .unwrap();

            // Padding and a control character ride in and are stripped out.
            handle_request(
                &writer,
                &state,
                2,
                DaemonRequest::SetLabel {
                    session_id: session_id.into(),
                    label: "  now the head name\u{7}  ".into(),
                    role: None,
                },
            )
            .unwrap();

            // The snapshot the dashboard reads carries the new name.
            assert_eq!(
                daemon_session(&state, session_id).unwrap().snapshot().label,
                "now the head name"
            );
            // And it reached the disk, so a restarted daemon keeps it.
            let on_disk: DaemonSession = serde_json::from_slice(
                &fs::read(paths.sessions.join(format!("{session_id}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(on_disk.label, "now the head name");

            // An id nobody knows is an error, not a silent ack.
            assert!(
                handle_request(
                    &writer,
                    &state,
                    3,
                    DaemonRequest::SetLabel {
                        session_id: "muxloomd-terminal-nobody".into(),
                        label: "x".into(),
                        role: None,
                    },
                )
                .is_err()
            );

            daemon_session(&state, session_id).unwrap().stop().unwrap();
            drop(client);
            discard_root(paths.root);
        }

        #[test]
        fn set_label_renames_a_persisted_session_on_disk() {
            let initial = test_state("setlabel-persisted");
            let paths = initial.paths.clone();
            drop(initial);
            let session_id = "muxloomd-claude-setlabel";
            let metadata_path = paths.sessions.join(format!("{session_id}.json"));
            persist_session_metadata(
                &metadata_path,
                &DaemonSession {
                    id: session_id.into(),
                    kind: "claude".into(),
                    path: "/tmp/project".into(),
                    label: "original".into(),
                    temporary: false,
                    created_at: 42,
                    archived_at: None,
                    pid: None,
                    dead: true,
                    archived: true,
                    recap: None,
                    title: None,
                    thread: None,
                    seed: None,
                    first_prompt: None,
                    resumed_from: None,
                    resumed_to: None,
                    working: false,
                    needs_attention: false,
                    attention_reason: None,
                    composer: None,
                    parent: None,
                    powers: None,
                    used_at: None,
                    profile: None,
                    profile_auto: false,
                    task_root: None,
                    role: None,
                    parent_machine: None,
                },
            )
            .unwrap();

            // A fresh daemon that reloaded the persisted session can rename it.
            let state = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            let (client, server) = UnixStream::pair().unwrap();
            let writer = Arc::new(Mutex::new(server));
            handle_request(
                &writer,
                &state,
                1,
                DaemonRequest::SetLabel {
                    session_id: session_id.into(),
                    label: "  renamed afterwards  ".into(),
                    role: None,
                },
            )
            .unwrap();

            let reloaded: DaemonSession =
                serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
            assert_eq!(reloaded.label, "renamed afterwards");

            drop(client);
            discard_root(paths.root);
        }

        /// The environment variables this test touches, put back when it ends.
        struct Environment {
            saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        }

        impl Environment {
            fn clear(names: &[&'static str]) -> Self {
                let saved = names
                    .iter()
                    .map(|name| (*name, std::env::var_os(name)))
                    .collect();
                // SAFETY: the suite runs one test at a time, and the guard
                // puts every value back before the next test can look.
                unsafe {
                    for name in names {
                        std::env::remove_var(name);
                    }
                }
                Self { saved }
            }

            fn set(&self, name: &str, value: impl AsRef<std::ffi::OsStr>) {
                // SAFETY: as above.
                unsafe { std::env::set_var(name, value) };
            }
        }

        impl Drop for Environment {
            fn drop(&mut self) {
                // SAFETY: as above.
                unsafe {
                    for (name, value) in &self.saved {
                        match value {
                            Some(value) => std::env::set_var(name, value),
                            None => std::env::remove_var(name),
                        }
                    }
                }
            }
        }

        /// A launch must not inherit `./.local/bin`: with no home that is a
        /// folder in the daemon's launch directory, not this user's, and a
        /// same-named executable there would shadow the one the session meant
        /// to run.
        #[test]
        fn a_launch_path_only_gets_a_home_bin_when_there_is_a_home() {
            let environment =
                Environment::clear(&["HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "PATH"]);
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "muxloom-launch-path-{}-{nonce}",
                std::process::id()
            ));
            let bin = root.join("path");
            fs::create_dir_all(&bin).unwrap();
            environment.set("PATH", &bin);
            assert_eq!(path_with_home_bin(), None);

            let profile = root.join("profile");
            environment.set("USERPROFILE", &profile);
            let paths: Vec<_> = std::env::split_paths(&path_with_home_bin().unwrap()).collect();
            assert_eq!(paths.first(), Some(&profile.join(".local/bin")));
            assert_eq!(paths.get(1), Some(&bin));
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn deep_alt_screen_adoption_preserves_mouse_paste_focus_and_render_history_modes() {
            // 1. Adoption after >2 MiB of alt-screen differential redraws must
            //    preserve `?1049h` AND startup mouse/paste/focus modes (`?1003h`,
            //    `?1006h`, `?2004h`, `?1004h`) in both `adopted.screen` and the
            //    initial `OpenStream::Pty` snapshot sent to attaching viewers.
            let state = test_state("adoptmodes");
            let paths = state.paths.clone();
            let session_id = "muxloomd-agy-adoptmodes";
            let launched = launch_session(
                &state,
                session_id.into(),
                "agy".into(),
                "/tmp".into(),
                "adoptmodes".into(),
                false,
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    "printf '\\033[?1049h\\033[?2004h\\033[?1004h\\033[?1002h\\033[?1003h\\033[?1006h'; \
                     head -c 2359296 /dev/zero | tr '\\0' a; \
                     printf '\\033[1;1HAGY-LIVE-ALT'; \
                     while :; do sleep 0.1; done"
                        .into(),
                ],
                vec![],
                1,
                80,
                24,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if fs::metadata(&launched.history_path)
                    .map(|m| m.len() > RECENT_OUTPUT_LIMIT as u64 + 4096)
                    .unwrap_or(false)
                    && launched.visible_screen().contains("AGY-LIVE-ALT")
                {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            state.draining.store(true, Ordering::Release);
            drop(launched);
            drop(state);

            let restarted = Arc::new(DaemonState::new(paths.clone(), KeeperMode::InProcess));
            adopt_keeper_sessions(&restarted);
            let adopted = daemon_session(&restarted, session_id).expect("adopted agy session");
            let snapshot = adopted.screen_snapshot();
            let mut client_parser = vt100::Parser::new(24, 80, 100);
            let mut client_inline = InlineScrollback::default();
            client_inline.process(&mut client_parser, &snapshot);
            assert!(
                client_parser.screen().alternate_screen(),
                "attaching client must enter alternate screen after >2 MiB adoption"
            );
            assert_eq!(
                client_parser.screen().mouse_protocol_mode(),
                vt100::MouseProtocolMode::AnyMotion,
                "attaching client must retain ?1003h mouse tracking after >2 MiB adoption"
            );
            assert_eq!(
                client_parser.screen().mouse_protocol_encoding(),
                vt100::MouseProtocolEncoding::Sgr,
                "attaching client must retain ?1006h SGR mouse encoding after >2 MiB adoption"
            );
            assert!(
                client_parser.screen().bracketed_paste(),
                "attaching client must retain ?2004h bracketed paste after >2 MiB adoption"
            );
            assert!(
                client_inline.focus_events(),
                "attaching client must retain ?1004h focus reporting after >2 MiB adoption"
            );

            // 2. `render_history_file` on a >256 KiB pure alt-screen log seeds
            //    `?1049h` from byte 0 and reports `alternate_screen: true` and
            //    `reached_start: true` (0 scrollback rows), while a shell log
            //    with primary rows underneath an alt-screen TUI widens past the
            //    alt-screen tail to recover the primary scrollback rows!
            let pure_read = render_history_file(
                &adopted.history_path,
                80,
                24,
                20,
                24,
                SCROLLBACK_SEED_BYTES_MIN,
                SCROLLBACK_SEED_BYTES_MAX,
                Anchor::Grid,
                true,
            )
            .unwrap();
            assert!(pure_read.alternate_screen);
            assert!(
                pure_read.reached_start,
                "pure alt-screen session with zero primary output has no older scrollback"
            );
            assert_eq!(pure_read.offset_from_bottom, 0);

            let mixed_path = paths.history.join("mixed-primary-alt.ansi");
            let mut mixed_bytes = Vec::new();
            for idx in 1..=60 {
                mixed_bytes.extend_from_slice(format!("PRIMARY-LINE-{idx:02}\r\n").as_bytes());
            }
            mixed_bytes.extend_from_slice(b"\x1b[?1049h");
            for idx in 0..8_000 {
                mixed_bytes.extend_from_slice(
                    format!("\x1b[1;1HVIM-ALT-REDRAW-{idx:05}-PADDING-BYTES-HERE").as_bytes(),
                );
            }
            fs::write(&mixed_path, &mixed_bytes).unwrap();
            assert!(mixed_bytes.len() as u64 > SCROLLBACK_SEED_BYTES_MIN);

            let mixed_read = render_history_file(
                &mixed_path,
                80,
                24,
                30,
                24,
                SCROLLBACK_SEED_BYTES_MIN,
                SCROLLBACK_SEED_BYTES_MAX,
                Anchor::Grid,
                true,
            )
            .unwrap();
            let mixed_text = String::from_utf8_lossy(&mixed_read.rows);
            assert!(
                mixed_read.alternate_screen,
                "mixed log ended on the alternate screen"
            );
            assert!(
                mixed_read.offset_from_bottom >= 30 && mixed_text.contains("PRIMARY-LINE-"),
                "paging scrollback over alt-screen must widen past alt-screen redraws to recover primary shell rows: offset={} text={mixed_text:?}",
                mixed_read.offset_from_bottom
            );

            let _ = adopted.stop();
            adopted.send_quit();
            discard_root(paths.root);
        }
    }
}

#[cfg(unix)]
pub use platform::*;

#[cfg(not(unix))]
mod unsupported {
    use anyhow::{Result, bail};

    #[derive(Debug, Clone)]
    pub struct DaemonPaths;

    impl DaemonPaths {
        pub fn discover() -> Result<Self> {
            bail!("muxloomd is currently supported on Unix targets")
        }
    }

    pub fn serve(_: &DaemonPaths) -> Result<()> {
        bail!("muxloomd is currently supported on Unix targets")
    }

    pub fn bridge(_: &DaemonPaths) -> Result<()> {
        bail!("muxloomd is currently supported on Unix targets")
    }

    pub fn stop(_: &DaemonPaths) -> Result<()> {
        bail!("muxloomd is currently supported on Unix targets")
    }

    pub fn request_status(_: &DaemonPaths) -> Result<crate::daemon_protocol::DaemonResponse> {
        bail!("muxloomd is currently supported on Unix targets")
    }
}

#[cfg(not(unix))]
pub use unsupported::*;
