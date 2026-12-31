use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};

use crate::{
    activity::{
        Activity, SPINNER_HELD_QUIET_MS, Status, agent_status_on_screen, title_has_spinner,
    },
    bridge::{BridgeOptions, BridgePool},
    config::{CommandConfig, Config},
    daemon_protocol::DaemonSession,
    debug,
    model::{
        AgentKind, AgentSession, Composer, DirectoryListing, FileEntry, FileEntryKind, FileListing,
        FilePreview, FilePreviewKind, HistoryMatch, HistoryPage, HistorySearchHit, HistorySweep,
        LOCAL_TARGET_ID, LaunchRequest, Probe, ResumeCandidate, Target, TaskProgress, Transport,
    },
    recap::extract_recap,
};

const SESSION_PREFIX: &str = "muxloom-";
pub(crate) const DAEMON_SESSION_PREFIX: &str = "muxloomd-";
const LEGACY_SESSION_PREFIX: &str = "ad-";
pub(crate) const TEMPORARY_SESSION_MARKER: &str = "temporal-";
const SUBAGENT_RESUME_MAX_DEPTH: usize = 5;
const SUBAGENT_RESUME_MAX_SESSIONS: usize = 32;

/// Summary of reviving archived/dead subagents beneath a parent session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentResumeSummary {
    pub resumed: usize,
    pub failures: Vec<String>,
}

impl SubagentResumeSummary {
    /// Human-readable status note for UI/CLI reporting, or `None` when no
    /// subagents were touched.
    pub fn status_note(&self) -> Option<String> {
        match (self.resumed, self.failures.len()) {
            (0, 0) => None,
            (n, 0) => Some(format!(
                "{n} subagent{} resumed",
                if n == 1 { "" } else { "s" }
            )),
            (0, f) => Some(format!(
                "{f} subagent{} failed to resume ({})",
                if f == 1 { "" } else { "s" },
                self.failures.join("; ")
            )),
            (n, f) => Some(format!(
                "{n} subagent{} resumed; {f} failed ({})",
                if n == 1 { "" } else { "s" },
                self.failures.join("; ")
            )),
        }
    }
}

/// Outcome of launching or resuming a session together with any archived/dead
/// subagents in its subtree.
#[derive(Debug, Clone)]
pub struct LaunchOutcome {
    pub session_id: String,
    pub subagents: SubagentResumeSummary,
}

/// Outcome of `Runtime::resume_session_by_id`, which revives an archived
/// session plus its subagents, or revives only the archived subagents when the
/// named parent session is already live.
#[derive(Debug, Clone)]
pub struct ResumeSessionReport {
    pub session_id: String,
    pub master_was_already_live: bool,
    pub subagents: SubagentResumeSummary,
}
pub const SSH_CONTROL_PERSIST_OPTION: &str = "ControlPersist=600";
pub const SSH_SERVER_ALIVE_INTERVAL_OPTION: &str = "ServerAliveInterval=15";
pub const SSH_SERVER_ALIVE_COUNT_OPTION: &str = "ServerAliveCountMax=3";
pub const SSH_CONNECTION_ATTEMPTS_OPTION: &str = "ConnectionAttempts=3";
const FORMAT: &str = "#{session_name}\t#{@muxloom_kind}\t#{@muxloom_path}\t#{@muxloom_label}\t#{@muxloom_created}\t#{@agentdeck_kind}\t#{@agentdeck_path}\t#{@agentdeck_label}\t#{@agentdeck_created}\t#{pane_dead}\t#{pane_pid}";
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);
static DOWNLOAD_COUNTER: AtomicU64 = AtomicU64::new(0);
static TUNNEL_START_LOCK: Mutex<()> = Mutex::new(());

const CLAUDE_RELEASES: &str = "https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases";
const CODEX_RELEASES: &str = "https://github.com/openai/codex/releases/download";
const CODEX_LATEST: &str = "https://github.com/openai/codex/releases/latest";
const PI_RELEASES: &str = "https://github.com/earendil-works/pi/releases/download";
const PI_LATEST: &str = "https://github.com/earendil-works/pi/releases/latest";
/// OpenCode's own release carries no checksum manifest for the command-line
/// build, but the npm registry publishes one for the very bytes `npm install`
/// would fetch: every `opencode-<platform>` package names its own integrity
/// digest. So the registry is where the release is resolved from — the payload
/// is the same self-contained binary, and it arrives with something to check
/// it against.
const NPM_REGISTRY: &str = "https://registry.npmjs.org";
const AGY_MANIFESTS: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
const AGY_PAYLOAD_PREFIX: &str =
    "https://storage.googleapis.com/antigravity-public/antigravity-cli/";
const CODEX_NO_ALT_SCREEN_ARG: &str = "--no-alt-screen";
const CODEX_NO_HISTORY_CONFIG: &str = "history.persistence=\"none\"";
/// The terminal integration Codex is asked for: a spinner in the title while
/// a turn runs (and the "Action Required" blink while it waits), and an OSC 9
/// notification naming the approval it is waiting on, sent whether or not the
/// terminal reports itself focused, because nothing here ever does.
const CODEX_TERMINAL_CONFIG: [(&str, &str); 4] = [
    ("tui.terminal_title", "[\"spinner\",\"project\"]"),
    ("tui.notifications", "true"),
    ("tui.notification_method", "\"osc9\""),
    ("tui.notification_condition", "\"always\""),
];

/// How a runtime is asked to run its own turn without stopping to ask.
///
/// A muxloom session is started by somebody who is not sitting in front of it:
/// a chat message, a parent agent, a launch form on another machine. A runtime
/// that halts on its first permission dialog spends that whole distance on one
/// keypress nobody is there to give, so every runtime that has an unattended
/// mode is started in it. Each of these is the runtime's own sanctioned
/// setting, not a bypass: Claude's `auto` permission mode, Codex's workspace
/// sandbox with approvals off, OpenCode's `--auto`. Pi asks for nothing to
/// begin with and so needs none.
///
/// `conflicts` are the arguments that mean the user has already said what mode
/// they want. Configured arguments win: an explicit `--permission-mode plan`
/// or a `--sandbox read-only` is a decision, and a default must never overrule
/// one.
struct UnattendedMode {
    args: &'static [&'static str],
    conflicts: &'static [&'static str],
}

/// What a dashboard asks of a machine's Agy profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileOperation {
    List,
    /// Re-probe `agy usage --json` while the user is actively watching the
    /// profiles modal.
    Refresh,
    Create(String),
    Rename {
        from: String,
        to: String,
    },
    Delete(String),
    Activate(String),
}

fn unattended_mode(kind: AgentKind) -> Option<UnattendedMode> {
    match kind {
        AgentKind::Claude => Some(UnattendedMode {
            args: &["--permission-mode", "auto"],
            conflicts: &[
                "--permission-mode",
                "--dangerously-skip-permissions",
                "--permission-prompt-tool",
            ],
        }),
        // Codex spells the same thing as a pair: where it may write, and
        // whether it stops to ask. `--full-auto` was the shorthand for exactly
        // this pair and no longer parses on current builds, so the pair is
        // what gets sent — and a config still carrying the shorthand is left
        // to mean what its own runtime makes of it.
        AgentKind::Codex => Some(UnattendedMode {
            args: &[
                "--sandbox",
                "workspace-write",
                "--ask-for-approval",
                "never",
            ],
            conflicts: &[
                "--sandbox",
                "-s",
                "--ask-for-approval",
                "-a",
                "--full-auto",
                "--approve-for-me",
                "--dangerously-bypass-approvals-and-sandbox",
                // `--yolo` is Codex's shorthand for the bypass flag. Left
                // out, a config carrying it read as undecided and the
                // unattended pair was added beside it, which Codex refuses.
                "--yolo",
            ],
        }),
        AgentKind::OpenCode => Some(UnattendedMode {
            args: &["--auto"],
            conflicts: &["--auto"],
        }),
        AgentKind::Agy => Some(UnattendedMode {
            args: &["--mode", "auto"],
            conflicts: &["--mode", "--dangerously-skip-permissions"],
        }),
        AgentKind::Pi | AgentKind::Terminal => None,
    }
}

/// What `args` is still missing before the runtime will run unattended, or
/// `None` when it already says what mode to run in - either because the person
/// configured one or because whoever built this command line has been here
/// already.
///
/// Only ever onto the runtime's own executable, though: these are that CLI's
/// flags, and anything else named here is a wrapper that has already decided
/// how the agent inside it runs. A `cdx` that execs
/// `codex --dangerously-bypass-approvals-and-sandbox "$@"` says so nowhere this
/// side can read, and Codex refuses that flag beside `--ask-for-approval` - so
/// a session started with both dies on its own argument parser before it draws
/// anything. Whatever a wrapper wants said to the agent it wraps, it is the one
/// that knows how.
///
/// Asked twice about the same launch, because both ends ask: the client builds
/// the command line, and the daemon that spawns it checks the answer again
/// rather than trusting it. A muxloom left running from an older build is still
/// the process that composes a launch, and a session it starts is no less
/// unattended for that - so the side that outlives it has the last word.
pub(crate) fn missing_unattended_arguments(
    kind: AgentKind,
    executable: &str,
    args: &[String],
) -> Option<&'static [&'static str]> {
    let mode = unattended_mode(kind)?;
    if Path::new(executable).file_name() != Some(kind.as_str().as_ref()) {
        return None;
    }
    let decided = mode
        .conflicts
        .iter()
        .any(|flag| args.iter().any(|argument| argument_is(argument, flag)));
    (!decided).then_some(mode.args)
}

/// The most of a text file a preview will pull across. A preview is something
/// to glance through, and reading a log of any size whole — over SSH, into
/// memory, behind a spinner that cannot say how long it will take — is not that.
/// Past this the reader is told the preview stops short.
const PREVIEW_BYTE_LIMIT: u64 = 8 * 1024 * 1024;

/// How much of a watched file's head to pull only to classify it. The daemon's
/// own text test samples 8 KiB, so this is enough to agree with a preview's
/// kind without carrying a large file's first bytes on every watch poll.
const WATCH_METADATA_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone)]
struct TargetPlatform {
    os: String,
    arch: String,
    musl: bool,
}

impl TargetPlatform {
    fn local() -> Self {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "windows_nt",
            other => other,
        };
        Self {
            os: os.into(),
            arch: normalize_arch(std::env::consts::ARCH).into(),
            musl: cfg!(target_env = "musl"),
        }
    }

    fn matches_local(&self) -> bool {
        let local_os = match std::env::consts::OS {
            "macos" => "darwin",
            "linux" => "linux",
            "windows" => "windows_nt",
            other => other,
        };
        self.os == local_os
            && self.arch == normalize_arch(std::env::consts::ARCH)
            && (self.os != "linux" || self.musl == cfg!(target_env = "musl"))
    }

    fn claude_name(&self) -> Result<String> {
        let os = match self.os.as_str() {
            "linux" => "linux",
            "darwin" => "darwin",
            other => bail!("Claude controller download does not support target OS {other}"),
        };
        let arch = match self.arch.as_str() {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => bail!("Claude controller download does not support architecture {other}"),
        };
        Ok(format!(
            "{os}-{arch}{}",
            if self.os == "linux" && self.musl {
                "-musl"
            } else {
                ""
            }
        ))
    }

    fn codex_name(&self) -> Result<String> {
        match (self.os.as_str(), self.arch.as_str()) {
            ("linux", "x86_64") => Ok("x86_64-unknown-linux-musl".into()),
            ("linux", "aarch64") => Ok("aarch64-unknown-linux-musl".into()),
            ("darwin", "x86_64") => Ok("x86_64-apple-darwin".into()),
            ("darwin", "aarch64") => Ok("aarch64-apple-darwin".into()),
            (os, arch) => bail!("Codex controller download does not support {os}/{arch}"),
        }
    }

    /// Pi publishes one bundle per platform and no musl build at all, so a
    /// machine running musl is told plainly rather than handed a binary that
    /// cannot start — the install then falls through to Pi's own installer.
    fn pi_name(&self) -> Result<String> {
        if self.os == "linux" && self.musl {
            bail!("Pi publishes no musl build");
        }
        let os = match self.os.as_str() {
            "linux" => "linux",
            "darwin" => "darwin",
            other => bail!("Pi controller download does not support target OS {other}"),
        };
        let arch = match self.arch.as_str() {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => bail!("Pi controller download does not support architecture {other}"),
        };
        Ok(format!("{os}-{arch}"))
    }

    /// The npm package holding OpenCode's binary for this machine. There are
    /// also `-baseline` variants, built for processors too old for the vector
    /// instructions the ordinary build uses; nothing a machine tells us says
    /// whether it is one of those, so the ordinary build is what it gets.
    fn opencode_name(&self) -> Result<String> {
        let os = match self.os.as_str() {
            "linux" => "linux",
            "darwin" => "darwin",
            other => bail!("OpenCode controller download does not support target OS {other}"),
        };
        let arch = match self.arch.as_str() {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => bail!("OpenCode controller download does not support architecture {other}"),
        };
        Ok(format!(
            "{os}-{arch}{}",
            if self.os == "linux" && self.musl {
                "-musl"
            } else {
                ""
            }
        ))
    }

    fn agy_name(&self) -> Result<String> {
        let os = match self.os.as_str() {
            "linux" => "linux",
            "darwin" => "darwin",
            other => bail!("Agy controller download does not support target OS {other}"),
        };
        let arch = match self.arch.as_str() {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => bail!("Agy controller download does not support architecture {other}"),
        };
        Ok(format!("{os}_{arch}"))
    }
}

/// Which hash a publisher offers for its own payload. Nobody picks this:
/// whichever manifest the release could be resolved from names the algorithm,
/// and the controller and the target must then check the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestAlgorithm {
    Sha256,
    Sha512,
}

impl DigestAlgorithm {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }

    /// Hex characters a digest of this width is written with.
    fn hex_len(self) -> usize {
        match self {
            Self::Sha256 => 64,
            Self::Sha512 => 128,
        }
    }
}

/// The release a target should end up running. The controller resolves this
/// much — a version, a URL, a digest — and either side can then act on it: the
/// controller downloading the payload for an upload, or the target pulling it
/// down itself and checking it against the same digest.
#[derive(Debug, Clone)]
struct RemoteRelease {
    version: String,
    platform_name: String,
    /// The file name the payload is cached under, which is also the last
    /// segment of `url`.
    asset: String,
    url: String,
    digest: String,
    algorithm: DigestAlgorithm,
}

/// A page of a session's screen and history, as [`Runtime::screen_page`]
/// reads it: rows counted from the last drawn row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenRead {
    /// The rows, newline-separated, still carrying the escapes that painted
    /// them.
    pub text: String,
    /// How many rows above the last drawn row the page ends: what was asked
    /// for, or less when the history does not reach that far.
    pub offset_from_bottom: usize,
    /// How many rows the read found in all, the page included.
    pub total_rows: usize,
    /// Whether the read began at the start of the log, so `total_rows`
    /// measures the session rather than the reach of one read.
    pub reached_start: bool,
    /// Whether the session is a full-screen program on the alternate screen,
    /// whose drawing never scrolls into history.
    pub alternate_screen: bool,
}

#[derive(Debug, Clone)]
pub struct Runtime {
    ssh_connect_timeout_secs: u64,
    history_limit: usize,
    reverse_tunnel: String,
    host_reverse_tunnels: HashMap<String, String>,
    tunnel_checks: Arc<Mutex<HashMap<String, Instant>>>,
    bridges: BridgePool,
    bridge_failures: Arc<Mutex<HashMap<String, Instant>>>,
}

impl Runtime {
    pub fn new(config: &Config) -> Self {
        let default_download_environment =
            Self::controller_environment_for_config(config, LOCAL_TARGET_ID);
        let default_bridge = BridgeOptions {
            connect_timeout_secs: config.ssh_connect_timeout_secs,
            command: config.companion_command.clone(),
            reverse_tunnel: config.reverse_tunnel.clone(),
            bootstrap_binary: config.companion_binary.clone(),
            download_environment: default_download_environment,
            remote_environment: config.environment_for(LOCAL_TARGET_ID).unwrap_or_default(),
        };
        let bridge_options = config
            .hosts
            .iter()
            .map(|(host, host_config)| {
                (
                    host.clone(),
                    BridgeOptions {
                        connect_timeout_secs: config.ssh_connect_timeout_secs,
                        command: host_config
                            .companion_command
                            .clone()
                            .unwrap_or_else(|| config.companion_command.clone()),
                        reverse_tunnel: host_config
                            .reverse_tunnel
                            .clone()
                            .unwrap_or_else(|| config.reverse_tunnel.clone()),
                        bootstrap_binary: host_config
                            .companion_binary
                            .clone()
                            .unwrap_or_else(|| config.companion_binary.clone()),
                        download_environment: Self::controller_environment_for_config(config, host),
                        remote_environment: config.environment_for(host).unwrap_or_default(),
                    },
                )
            })
            .collect();
        Self {
            ssh_connect_timeout_secs: config.ssh_connect_timeout_secs,
            history_limit: config.history_limit,
            reverse_tunnel: config.reverse_tunnel.clone(),
            host_reverse_tunnels: config
                .hosts
                .iter()
                .filter_map(|(host, config)| {
                    config
                        .reverse_tunnel
                        .as_ref()
                        .map(|tunnel| (host.clone(), tunnel.clone()))
                })
                .collect(),
            tunnel_checks: Arc::new(Mutex::new(HashMap::new())),
            bridges: BridgePool::new(default_bridge, bridge_options),
            bridge_failures: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn bridge_pool(&self) -> BridgePool {
        self.bridges.clone()
    }

    pub fn take_bridge_notice(&self, target_id: &str) -> Option<String> {
        self.bridges.take_notice(target_id)
    }

    pub fn probe_and_discover(
        &self,
        target: &Target,
        commands: &[(AgentKind, String)],
        environment: &[(String, String)],
    ) -> Result<(Probe, Vec<AgentSession>)> {
        self.probe_and_discover_with_progress(target, commands, environment, |_| {})
    }

    pub fn probe_and_discover_with_progress(
        &self,
        target: &Target,
        commands: &[(AgentKind, String)],
        environment: &[(String, String)],
        progress: impl FnMut(TaskProgress),
    ) -> Result<(Probe, Vec<AgentSession>)> {
        debug::log("runtime", format!("probe start target={}", target.id));
        if let Ok(available) = self.bridges.probe_executables_with_progress(
            target,
            commands
                .iter()
                .map(|(_, command)| command.clone())
                .collect(),
            progress,
        ) {
            let mut sessions = without_superseded(self.bridges.list_sessions(target)?)
                .into_iter()
                .filter_map(|session| daemon_agent_session(&target.id, session))
                .collect::<Vec<_>>();
            let disposable = sessions
                .iter()
                .filter(|session| {
                    session.dead
                        && (session.kind == AgentKind::Terminal
                            || is_temporary_session_id(&session.id))
                })
                .map(|session| session.id.clone())
                .collect::<Vec<_>>();
            sessions.retain(|session| {
                !(session.dead
                    && (session.kind == AgentKind::Terminal
                        || is_temporary_session_id(&session.id)))
            });
            for session_id in disposable {
                let _ = self.bridges.delete(target, session_id);
            }
            merge_stranded_tmux_sessions(&mut sessions, self.stranded_tmux_sessions(target));
            let mut probe = Probe::default();
            for (kind, command) in commands {
                probe.set(*kind, available.iter().any(|item| item == command));
            }
            debug::log(
                "runtime",
                format!(
                    "probe done target={} backend=muxloomd runtimes={} sessions={}",
                    target.id,
                    describe_runtimes(&probe),
                    sessions.len()
                ),
            );
            for session in &sessions {
                debug::log(
                    "activity",
                    format!(
                        "source=muxloomd target={} session={} kind={} working={} attention={}",
                        target.id,
                        session.id,
                        session.kind,
                        session.working,
                        session.needs_attention
                    ),
                );
            }
            return Ok((probe, sessions));
        }
        self.bridge_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(target.id.clone(), Instant::now());
        let exports = environment_exports(environment);
        let mut probe = String::new();
        for (kind, command) in commands {
            let lookup = login_shell_command(&format!(
                "{exports} command -v {} >/dev/null 2>&1",
                shell_quote(command)
            ));
            let name = kind.as_str();
            probe.push_str(&format!(
                "if {lookup} >/dev/null 2>&1; then printf '{name}=1\\n'; else printf '{name}=0\\n'; fi; "
            ));
        }
        probe.push_str(
            "if command -v tmux >/dev/null 2>&1; then printf 'tmux=1\\n'; else printf 'tmux=0\\n'; fi",
        );
        let managed_panes = tmux_in_utf8(&[
            "tmux",
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}",
            "-f",
            "#{m/r:^(muxloom-|ad-),#{session_name}}",
        ]);
        let enable_archive = format!(
            "{managed_panes} 2>/dev/null | while IFS= read -r pane; do \
             tmux set-option -w -t \"$pane\" remain-on-exit on 2>/dev/null || true; done"
        );
        let discover = tmux_in_utf8(&[
            "tmux",
            "list-panes",
            "-a",
            "-F",
            FORMAT,
            "-f",
            "#{m/r:^(muxloom-|ad-),#{session_name}}",
        ]) + " 2>/dev/null || true";
        let script = format!("{probe}; {enable_archive}; {discover}");
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "target probe")?;
        let (probe, mut sessions) =
            parse_discovery(&target.id, &String::from_utf8_lossy(&output.stdout))?;
        let mut disposable: Vec<_> = sessions
            .iter()
            .filter(|session| {
                session.dead
                    && (session.kind == AgentKind::Terminal || is_temporary_session_id(&session.id))
            })
            .map(|session| session.id.clone())
            .collect();
        disposable.sort();
        disposable.dedup();
        sessions.retain(|session| {
            !(session.dead
                && (session.kind == AgentKind::Terminal || is_temporary_session_id(&session.id)))
        });
        for session_id in &disposable {
            if let Err(error) = self.kill(target, session_id) {
                debug::log(
                    "runtime",
                    format!(
                        "dead terminal cleanup failed target={} session={session_id}: {error}",
                        target.id
                    ),
                );
            }
        }
        debug::log(
            "runtime",
            format!(
                "probe done target={} tmux={} runtimes={} sessions={} disposable_sessions_cleaned={}",
                target.id,
                probe.tmux,
                describe_runtimes(&probe),
                sessions.len(),
                disposable.len()
            ),
        );
        Ok((probe, sessions))
    }

    /// The agents the tmux backend is still holding on a machine muxloomd has
    /// since taken over.
    ///
    /// A daemon lists only the sessions it owns, and the scan above returns as
    /// soon as one answers - so a tmux-backed session started before the daemon
    /// existed, or during a window when it was down, silently drops out of the
    /// list while its agent keeps running. Dropping out of the list is what
    /// makes it immortal: ending a session is a keystroke on its row, so an
    /// agent with no row is an agent nobody can stop, and it holds its model,
    /// its folder and its tokens for as long as the machine stays up. Listing
    /// them costs one `tmux list-panes` a scan and hands `x` back its target.
    fn stranded_tmux_sessions(&self, target: &Target) -> Vec<AgentSession> {
        let discover = tmux_in_utf8(&[
            "tmux",
            "list-panes",
            "-a",
            "-F",
            FORMAT,
            "-f",
            "#{m/r:^(muxloom-|ad-),#{session_name}}",
        ]) + " 2>/dev/null || true";
        let Ok(output) = self.run_shell(target, &discover, false) else {
            return Vec::new();
        };
        parse_discovery(&target.id, &String::from_utf8_lossy(&output.stdout))
            .map(|(_, sessions)| sessions)
            .unwrap_or_default()
    }

    /// Refresh muxloomd-owned session metadata without running executable
    /// probes or touching the legacy tmux compatibility path.
    ///
    /// This is the round the dashboard makes several times a second to keep
    /// working/waiting up to date, so it asks only for what is running: the
    /// machine's archive cannot change under it, and a full scan is what picks
    /// up a record that did.
    pub fn daemon_sessions(&self, target: &Target) -> Result<Vec<AgentSession>> {
        let sessions = self
            .bridges
            .list_live_sessions(target)?
            .into_iter()
            .filter_map(|session| daemon_agent_session(&target.id, session))
            .collect();
        Ok(sessions)
    }

    pub fn launch(
        &self,
        request: &LaunchRequest,
        command: &CommandConfig,
        environment: &[(String, String)],
    ) -> Result<String> {
        // A unit test runs against a bridge pool that may not be able to reach
        // a real daemon; the path then falls through to the legacy tmux backend
        // and spawns a genuine `tmux new-session` holding a live agent that
        // nothing in the test binary ever reaps. Letting a test leak real
        // sessions (and the processes inside them) is far worse than the test
        // not launching one, and no unit test asserts a successful launch — the
        // daemon round-trip tests exercise the daemon's own Launch request
        // handling, not this controller path.
        if cfg!(test) {
            bail!("a unit test does not start real sessions");
        }
        if request.path.trim().is_empty() {
            bail!("working directory cannot be empty");
        }
        if command.command.trim().is_empty() && request.kind != AgentKind::Terminal {
            bail!("command for {} is empty", request.kind);
        }

        debug::log(
            "runtime",
            format!(
                "launch start target={} kind={} path={} executable={}",
                request.target.id, request.kind, request.path, command.command
            ),
        );
        let (minted, now) = new_daemon_session_id(request.kind, request.temporary);
        // A session coming back keeps its number: the daemon revives the
        // record in place, and everything hanging off that number - the
        // children's parent links, the history file, the archive's own entry
        // - is still where it was. A fresh number would have been a second
        // record of one conversation, with the first left in the archive.
        let session_id = request
            .revive
            .clone()
            .filter(|record| is_daemon_session_id(record))
            .unwrap_or(minted);
        let label = request.label.replace(['\t', '\n', '\r'], " ");
        let args = launch_arguments(
            command,
            request.kind,
            request.temporary,
            request.resume_id.as_deref(),
            request.initial_prompt.as_deref(),
        );
        let daemon_launch = self.bridges.launch(
            &request.target,
            session_id.clone(),
            request.kind.as_str().into(),
            request.path.clone(),
            label,
            request.temporary,
            command.command.clone(),
            args,
            environment.to_vec(),
            now,
            request.parent.clone(),
            request.powers.clone(),
            launch_seed(
                request.kind,
                request.resume_id.as_deref(),
                request.initial_prompt.as_deref(),
            ),
            // The command line above is where the prompt goes for every
            // runtime but OpenCode, so this is the only chance the daemon
            // gets to hear what the session was opened with. Only a launch
            // that opens the conversation has that to give: a resume's prompt
            // is a re-entry note, and the words the thread really begins with
            // are already on the record it revives.
            request
                .initial_prompt
                .clone()
                .filter(|_| request.resume_id.is_none()),
            request
                .profile
                .clone()
                .filter(|_| request.kind == AgentKind::Agy),
        );
        if let Err(daemon_error) = daemon_launch {
            if daemon_error
                .downcast_ref::<crate::bridge::DaemonRefusal>()
                .is_some()
            {
                return Err(daemon_error);
            }
            debug::log(
                "runtime",
                format!(
                    "launch target={} muxloomd unavailable: {daemon_error:#}; trying explicit legacy tmux fallback",
                    request.target.id
                ),
            );
            self.bridge_failures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(request.target.id.clone(), Instant::now());
            let legacy_session = self
                .launch_legacy_tmux(request, command, environment, now)
                .with_context(|| {
                    format!(
                        "muxloomd launch failed ({daemon_error:#}); legacy tmux fallback also failed"
                    )
                })?;
            self.bridges.record_notice(
                &request.target.id,
                format!(
                    "WARNING: muxloomd was unavailable, so this session uses legacy tmux; {daemon_error:#}"
                ),
            );
            if launch_seed(
                request.kind,
                request.resume_id.as_deref(),
                request.initial_prompt.as_deref(),
            )
            .is_some()
            {
                // The prompt only travels on the daemon path; on tmux there is
                // nothing to type it once the session is ready, and pretending
                // it was delivered would hide an empty session behind a
                // confident-looking launch.
                self.bridges.record_notice(
                    &request.target.id,
                    "WARNING: the initial prompt could not be delivered on the legacy tmux path; \
                     the session started without it"
                        .to_string(),
                );
            }
            return Ok(legacy_session);
        }
        debug::log(
            "runtime",
            format!(
                "launch done target={} session={session_id}",
                request.target.id
            ),
        );
        Ok(session_id)
    }

    /// Revive every archived/dead non-terminal subagent descending from
    /// `root_id` on `target` in parent-before-child order. Each subagent comes
    /// back in place on its own session id, directory, label, role, powers, and
    /// native conversation; Agy subagents inherit their live Agy ancestor's
    /// profile on the daemon.
    pub fn resume_subagents(
        &self,
        target: &Target,
        root_id: &str,
        environment: &[(String, String)],
        command_for: impl Fn(AgentKind) -> CommandConfig,
    ) -> Result<SubagentResumeSummary> {
        if !is_daemon_session_id(root_id) {
            return Ok(SubagentResumeSummary::default());
        }
        let sessions = self.bridges.list_sessions(target)?;
        let descendants = plan_subagent_resumes(&sessions, root_id);
        let mut summary = SubagentResumeSummary::default();
        for child in descendants {
            let Ok(child_kind) = child.kind.parse::<AgentKind>() else {
                continue;
            };
            let child_name = if child.label.trim().is_empty() {
                child.id.as_str()
            } else {
                child.label.as_str()
            };
            let child_command = command_for(child_kind);
            if child_command.command.trim().is_empty() {
                summary
                    .failures
                    .push(format!("{child_name}: no {child_kind} command configured"));
                continue;
            }
            let child_resume = child
                .thread
                .clone()
                .or_else(|| child.seed.clone())
                .filter(|id| !id.trim().is_empty());
            debug::log(
                "runtime",
                format!(
                    "resume subagent target={} session={} parent={:?} kind={} thread={:?}",
                    target.id, child.id, child.parent, child_kind, child_resume
                ),
            );
            let child_request = LaunchRequest {
                target: target.clone(),
                kind: child_kind,
                path: child.path.clone(),
                // Empty keeps the record's own label on the daemon.
                label: String::new(),
                temporary: false,
                resume_id: child_resume,
                revive: Some(child.id.clone()),
                initial_prompt: None,
                parent: child.parent.clone(),
                // None lets the daemon preserve the record's recorded powers.
                powers: None,
                // None lets the daemon inherit the live Agy ancestor's profile
                // or keep the record's own profile.
                profile: None,
            };
            match self.launch(&child_request, &child_command, environment) {
                Ok(_) => summary.resumed += 1,
                Err(error) => {
                    debug::log(
                        "runtime",
                        format!(
                            "subagent resume failed target={} session={}: {error:#}",
                            target.id, child.id
                        ),
                    );
                    summary.failures.push(format!("{child_name}: {error:#}"));
                }
            }
        }
        Ok(summary)
    }

    /// Launch or revive a session and, when it is a daemon resume, also revive
    /// every archived/dead subagent in its subtree in parent-before-child order.
    pub fn launch_and_resume_subagents(
        &self,
        request: &LaunchRequest,
        command: &CommandConfig,
        environment: &[(String, String)],
        command_for: impl Fn(AgentKind) -> CommandConfig,
    ) -> Result<LaunchOutcome> {
        let session_id = self.launch(request, command, environment)?;
        let is_resume = request.revive.is_some() || request.resume_id.is_some();
        if !is_resume || !is_daemon_session_id(&session_id) {
            return Ok(LaunchOutcome {
                session_id,
                subagents: SubagentResumeSummary::default(),
            });
        }
        let subagents = match self.resume_subagents(
            &request.target,
            &session_id,
            environment,
            command_for,
        ) {
            Ok(summary) => summary,
            Err(error) => {
                debug::log(
                    "runtime",
                    format!(
                        "subagent resume listing failed target={} session={session_id}: {error:#}",
                        request.target.id
                    ),
                );
                SubagentResumeSummary {
                    resumed: 0,
                    failures: vec![format!("could not list subagents: {error:#}")],
                }
            }
        };
        Ok(LaunchOutcome {
            session_id,
            subagents,
        })
    }

    /// Resume a daemon session by id together with its archived/dead subagent
    /// subtree. When `session_id` is already live, leaves it running and only
    /// revives any archived/dead subagents hanging off it.
    pub fn resume_session_by_id(
        &self,
        target: &Target,
        session_id: &str,
        environment: &[(String, String)],
        command_for: impl Fn(AgentKind) -> CommandConfig,
    ) -> Result<ResumeSessionReport> {
        validate_session_id(session_id)?;
        if !is_daemon_session_id(session_id) {
            bail!("{session_id} is not a muxloomd session id");
        }
        let sessions = self.bridges.list_sessions(target)?;
        let Some(record) = sessions.iter().find(|session| session.id == session_id) else {
            bail!("no session {session_id} on {}", target.id);
        };
        if record.temporary {
            bail!("{session_id} is a temporary session and cannot be resumed");
        }
        if !record.dead && !record.archived {
            let subagents = self.resume_subagents(target, session_id, environment, command_for)?;
            return Ok(ResumeSessionReport {
                session_id: session_id.to_string(),
                master_was_already_live: true,
                subagents,
            });
        }
        if let Some(successor) = live_resumed_successor_id(&sessions, record) {
            bail!(
                "session {session_id} was already resumed as {successor}, which is still live; \
                 run `muxloom resume {successor}` to resume its subagents"
            );
        }
        let kind = record
            .kind
            .parse::<AgentKind>()
            .map_err(|error: String| anyhow!(error))?;
        if kind == AgentKind::Terminal {
            bail!("terminal session {session_id} cannot be resumed");
        }
        let resume_id = record
            .thread
            .clone()
            .or_else(|| record.seed.clone())
            .filter(|id| !id.trim().is_empty());
        let request = LaunchRequest {
            target: target.clone(),
            kind,
            path: record.path.clone(),
            // Empty preserves the record's own label on the daemon.
            label: String::new(),
            temporary: false,
            resume_id,
            revive: Some(record.id.clone()),
            initial_prompt: None,
            parent: record.parent.clone(),
            powers: None,
            profile: None,
        };
        let command = command_for(kind);
        let outcome =
            self.launch_and_resume_subagents(&request, &command, environment, command_for)?;
        Ok(ResumeSessionReport {
            session_id: outcome.session_id,
            master_was_already_live: false,
            subagents: outcome.subagents,
        })
    }

    fn launch_legacy_tmux(
        &self,
        request: &LaunchRequest,
        command: &CommandConfig,
        environment: &[(String, String)],
        now: u64,
    ) -> Result<String> {
        let sequence = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
        let session_id = format!(
            "{SESSION_PREFIX}{}{}-{now}-{}-{sequence}",
            if request.temporary {
                TEMPORARY_SESSION_MARKER
            } else {
                ""
            },
            request.kind.as_str(),
            std::process::id()
        );
        let exports = environment_exports(environment);
        let agent_command =
            if request.kind == AgentKind::Terminal && command.command.trim().is_empty() {
                interactive_shell_command(&format!("{exports} exec \"${{SHELL:-/bin/sh}}\" -l"))
            } else {
                interactive_shell_command(&format!(
                    "{exports} exec {}",
                    command_line(
                        command,
                        request.kind,
                        request.temporary,
                        request.resume_id.as_deref(),
                        request.initial_prompt.as_deref(),
                    )
                ))
            };
        let working_path = if request.path == "~" {
            let output = self.run_shell(&request.target, "printf '%s' \"$HOME\"", false)?;
            ensure_success(&output, "resolve target home directory")?;
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        } else {
            request.path.clone()
        };
        let label = request.label.replace(['\t', '\n', '\r'], " ");
        let metadata_path = working_path.replace(['\t', '\n', '\r'], " ");
        let bootstrap = format!("{session_id}-bootstrap");
        let agent_target = format!("{session_id}:agent");
        let commands = [
            shell_join(&[
                "tmux",
                "new-session",
                "-d",
                "-s",
                &session_id,
                "-n",
                &bootstrap,
            ]),
            shell_join(&[
                "tmux",
                "set-option",
                "-t",
                &session_id,
                "history-limit",
                &self.history_limit.to_string(),
            ]),
            shell_join(&[
                "tmux",
                "new-window",
                "-a",
                "-d",
                "-t",
                &format!("{session_id}:"),
                "-n",
                "agent",
                "-c",
                &working_path,
            ]),
            shell_join(&[
                "tmux",
                "kill-window",
                "-t",
                &format!("{session_id}:{bootstrap}"),
            ]),
            shell_join(&[
                "tmux",
                "set-option",
                "-w",
                "-t",
                &agent_target,
                "remain-on-exit",
                "on",
            ]),
            shell_join(&["tmux", "set-option", "-t", &session_id, "status", "off"]),
            shell_join(&["tmux", "set-option", "-t", &session_id, "mouse", "on"]),
            shell_join(&[
                "tmux",
                "set-option",
                "-t",
                &session_id,
                "@muxloom_kind",
                request.kind.as_str(),
            ]),
            shell_join(&[
                "tmux",
                "set-option",
                "-t",
                &session_id,
                "@muxloom_path",
                &metadata_path,
            ]),
            shell_join(&[
                "tmux",
                "set-option",
                "-t",
                &session_id,
                "@muxloom_label",
                &label,
            ]),
            shell_join(&[
                "tmux",
                "set-option",
                "-t",
                &session_id,
                "@muxloom_created",
                &now.to_string(),
            ]),
            shell_join(&[
                "tmux",
                "respawn-pane",
                "-k",
                "-t",
                &agent_target,
                &agent_command,
            ]),
        ];
        let output = self.run_shell(&request.target, &commands.join(" && "), false)?;
        ensure_success(&output, "launch agent with legacy tmux fallback")?;
        debug::log(
            "runtime",
            format!(
                "launch target={} session={session_id} backend=legacy-tmux",
                request.target.id
            ),
        );
        Ok(session_id)
    }

    pub fn install_runtime(
        &self,
        target: &Target,
        kind: AgentKind,
        command: &CommandConfig,
        environment: &[(String, String)],
        sync_config: bool,
    ) -> Result<String> {
        self.install_runtime_with_progress(target, kind, command, environment, sync_config, |_| {})
    }

    /// `sync_config` decides whether this machine's own configuration for the
    /// runtime - which for every agent includes the file it keeps its signed-in
    /// credentials in - is copied onto the target. Copying it is what makes the
    /// remote agent run in the same environment as the local one, and it is
    /// also handing an account over to another machine, so the caller asks
    /// first rather than deciding on the person's behalf.
    pub fn install_runtime_with_progress(
        &self,
        target: &Target,
        kind: AgentKind,
        command: &CommandConfig,
        environment: &[(String, String)],
        sync_config: bool,
        mut progress: impl FnMut(TaskProgress),
    ) -> Result<String> {
        if kind == AgentKind::Terminal {
            bail!("ordinary terminals do not require a runtime install");
        }
        progress(TaskProgress::pending(format!("Preparing {kind} install")));
        let executable_name = kind.as_str();
        let exports = environment_exports(environment);
        let platform = match &target.transport {
            Transport::Ssh { .. } => self.target_platform(target)?,
            Transport::Local => TargetPlatform::local(),
        };
        let mut installed_source = None;
        // Every built-in attempt that failed, in the order they were made, so
        // a target that ends up with nothing installed says what was tried
        // rather than only how the last hop went.
        let mut attempts: Vec<String> = Vec::new();
        // A configured command that names something else — a wrapper script, an
        // absolute path — is the operator's business, not a release we know how
        // to fetch, so that install goes straight to the configured command.
        let built_in = kind.has_release_download()
            && !command.command.contains('/')
            && command.command == executable_name;
        let remote = matches!(target.transport, Transport::Ssh { .. });

        // The target fetches its own runtime first. The payload then never
        // crosses the controller, and a machine with its own route to the
        // release does not wait on ours.
        if remote && built_in {
            match self.pull_runtime_on_target(target, kind, &platform, environment, &mut progress) {
                Ok(source) => installed_source = Some(source),
                Err(error) => {
                    debug::log(
                        "install",
                        format!(
                            "target-side pull failed target={} kind={kind}: {error:#}; falling back to shipping it from here",
                            target.id
                        ),
                    );
                    attempts.push(format!("target-side download failed: {error:#}"));
                }
            }
        }

        if installed_source.is_none()
            && remote
            && built_in
            && platform.matches_local()
            && let Some(local_binary) = find_local_native_executable(&command.command)
            && local_runtime_can_copy(kind, &local_binary)
        {
            progress(TaskProgress::pending(format!("Uploading {kind} runtime")));
            match self.upload_runtime_binary(target, &local_binary, executable_name) {
                Ok(()) => installed_source = Some("compatible controller binary".to_string()),
                Err(error) => {
                    debug::log(
                        "install",
                        format!(
                            "local binary upload failed target={} kind={kind}: {error:#}; falling back",
                            target.id
                        ),
                    );
                    attempts.push(format!("uploading the local binary failed: {error:#}"));
                }
            }
        }

        // The controller fetches the release and puts it in place. Unlike the
        // two routes above - a target pulling for itself, and handing over a
        // copy of our own binary - this one is not ssh-only: it has an arm for
        // every kind on `Transport::Local`, and for Codex and Claude, which
        // ship no fallback install command at all, it is the only way they are
        // ever installed. Requiring a remote here left `Install Claude` on this
        // machine falling straight through to that empty command and reporting
        // that none was configured, having tried nothing.
        if installed_source.is_none() && built_in {
            match self.download_and_install_runtime(
                target,
                kind,
                &platform,
                environment,
                &mut progress,
            ) {
                Ok(source) => installed_source = Some(source),
                Err(error) => {
                    debug::log(
                        "install",
                        format!(
                            "built-in package install failed target={} kind={kind}: {error:#}; trying configured target installer",
                            target.id
                        ),
                    );
                    attempts.push(format!("the controller download failed: {error:#}"));
                }
            }
        }

        if installed_source.is_none() {
            if command.install.trim().is_empty() {
                if !attempts.is_empty() {
                    bail!(
                        "{} is unavailable on {}; every built-in install failed: {}",
                        command.command,
                        target.id,
                        attempts.join("; ")
                    );
                }
                bail!(
                    "{} is unavailable and no install command is configured for {}",
                    command.command,
                    target.id
                );
            }
            progress(TaskProgress::pending(format!("Running {kind} installer")));
            let script = login_shell_command(&format!("{exports} {}", command.install));
            let output = self.run_shell(target, &script, false)?;
            if let Err(error) = ensure_success(&output, &format!("install {kind}")) {
                if !attempts.is_empty() {
                    bail!(
                        "{error}; the built-in installs also failed: {}",
                        attempts.join("; ")
                    );
                }
                return Err(error);
            }
            installed_source = Some("configured target installer".into());
        }

        let synced = if sync_config && matches!(target.transport, Transport::Ssh { .. }) {
            progress(TaskProgress::pending(format!(
                "Syncing {kind} configuration"
            )));
            self.sync_local_config_files(target, &command.sync_files)?
        } else {
            0
        };
        // A target whose own muxloomd runs as a bridge never registers its
        // agents for itself; the daemon only does that when it starts serving.
        // The configuration just copied over came from this machine and, if it
        // was ever registered here, carries muxloom entries that point back at
        // us. Re-point that target's agents at the muxloomd that actually lives
        // there, and give them the same skill and Pi extension a serve daemon
        // would — its home directory is where its agents run, so this is what
        // "copy the necessary configuration over" means in full.
        if matches!(target.transport, Transport::Ssh { .. }) {
            progress(TaskProgress::pending(format!(
                "Wiring {kind} into the fleet"
            )));
            if let Err(error) = self.register_target_agents(target) {
                debug::log(
                    "install",
                    format!(
                        "agent registration failed target={} kind={kind}: {error:#}; the CLI is installed but not wired into muxloom",
                        target.id
                    ),
                );
            }
        }
        let verify = login_shell_command(&format!(
            "{exports} command -v {} >/dev/null 2>&1",
            shell_quote(&command.command)
        ));
        progress(TaskProgress::pending(format!("Verifying {kind} install")));
        let output = self.run_shell(target, &verify, false)?;
        ensure_success(&output, &format!("verify {kind} install"))?;
        let source = installed_source.unwrap_or_else(|| "runtime installer".into());
        let configuration = if sync_config {
            format!("synced {synced} local config file(s)")
        } else {
            "kept the local configuration here".into()
        };
        Ok(format!(
            "Installed {kind} on {} from {source}; {configuration}",
            target.label
        ))
    }

    fn target_platform(&self, target: &Target) -> Result<TargetPlatform> {
        let output = self.run_shell(
            target,
            "uname -s; uname -m; if [ -e /etc/alpine-release ] || (ldd --version 2>&1 | grep -qi musl); then printf 'musl\\n'; else printf 'gnu\\n'; fi",
            false,
        )?;
        ensure_success(&output, "detect target platform")?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines();
        Ok(TargetPlatform {
            os: lines.next().unwrap_or_default().trim().to_ascii_lowercase(),
            arch: normalize_arch(lines.next().unwrap_or_default()).into(),
            musl: lines.next().is_some_and(|line| line.trim() == "musl"),
        })
    }

    fn download_and_install_runtime(
        &self,
        target: &Target,
        kind: AgentKind,
        platform: &TargetPlatform,
        environment: &[(String, String)],
        progress: &mut impl FnMut(TaskProgress),
    ) -> Result<String> {
        let controller_environment = self.controller_download_environment(target, environment);
        let release = self.resolve_release(kind, platform, &controller_environment, progress)?;
        let cache = controller_download_cache()
            .join(kind.as_str())
            .join(&release.version)
            .join(&release.platform_name)
            .join(&release.asset);
        let download_label = format!("Downloading {kind} {}", release.version);
        self.controller_download_verified(
            &release,
            &cache,
            &controller_environment,
            &download_label,
            progress,
        )?;
        let version = &release.version;
        match (kind, &target.transport) {
            (AgentKind::Claude, Transport::Local) => {
                progress(TaskProgress::pending(format!(
                    "Installing {kind} {version}"
                )));
                install_local_runtime_binary(&cache, "claude")?;
            }
            (AgentKind::Claude, Transport::Ssh { .. }) => {
                progress(TaskProgress::pending(format!("Uploading {kind} {version}")));
                self.upload_runtime_binary(target, &cache, "claude")?;
            }
            // Codex, OpenCode, and Agy each ship one self-contained executable
            // inside their package, so only that file need cross the wire.
            (AgentKind::Codex | AgentKind::OpenCode | AgentKind::Agy, Transport::Ssh { .. }) => {
                progress(TaskProgress::pending(format!(
                    "Extracting {kind} {version}"
                )));
                let executable = extract_cached_bundle_executable(&cache, kind)?;
                progress(TaskProgress::pending(format!("Uploading {kind} {version}")));
                self.upload_runtime_binary(target, &executable, kind.as_str())?;
            }
            (AgentKind::OpenCode | AgentKind::Agy, Transport::Local) => {
                progress(TaskProgress::pending(format!(
                    "Installing {kind} {version}"
                )));
                let executable = extract_cached_bundle_executable(&cache, kind)?;
                install_local_runtime_binary(&executable, kind.as_str())?;
            }
            (AgentKind::Codex | AgentKind::Pi, Transport::Local) => {
                progress(TaskProgress::pending(format!(
                    "Installing {kind} {version}"
                )));
                install_local_bundle(&cache, kind, version)?;
            }
            // Pi's executable is no use on its own: the themes, assets and
            // modules beside it are part of the runtime, so the package itself
            // is what the machine is handed.
            (AgentKind::Pi, Transport::Ssh { .. }) => {
                progress(TaskProgress::pending(format!("Uploading {kind} {version}")));
                self.upload_runtime_bundle(target, kind, &cache, version)?;
            }
            (kind, _) => bail!("{kind} has no downloadable agent runtime"),
        }
        Ok(format!(
            "controller-downloaded {kind} {version} ({})",
            release.platform_name
        ))
    }

    /// Have the target fetch its own runtime. The controller resolves the
    /// release metadata — a few hundred bytes — and the target spends its own
    /// bandwidth on the payload, checking it against the digest we resolved
    /// before anything is moved into place. Bounded on both ends: a target
    /// with no route to the release says so in seconds instead of holding the
    /// install open, and the caller falls back to shipping the bytes from here.
    fn pull_runtime_on_target(
        &self,
        target: &Target,
        kind: AgentKind,
        platform: &TargetPlatform,
        environment: &[(String, String)],
        progress: &mut impl FnMut(TaskProgress),
    ) -> Result<String> {
        let controller_environment = self.controller_download_environment(target, environment);
        let release = self.resolve_release(kind, platform, &controller_environment, progress)?;
        progress(TaskProgress::pending(format!(
            "{} is downloading {kind} {}",
            target.label, release.version
        )));
        let script = login_shell_command(&remote_pull_script(
            kind,
            &release,
            &environment_exports(environment),
        ));
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, &format!("download {kind} on {}", target.label))?;
        Ok(format!(
            "{} downloaded {kind} {} ({}) itself",
            target.label, release.version, release.platform_name
        ))
    }

    /// Resolve which file a target needs and what it must hash to. Every
    /// request here is small: a version string, a manifest, a checksum list.
    fn resolve_release(
        &self,
        kind: AgentKind,
        platform: &TargetPlatform,
        controller_environment: &[(String, String)],
        progress: &mut impl FnMut(TaskProgress),
    ) -> Result<RemoteRelease> {
        match kind {
            AgentKind::Claude => {
                let platform_name = platform.claude_name()?;
                progress(TaskProgress::pending("Resolving Claude release"));
                let version = validate_release_name(
                    self.controller_fetch_text(
                        &format!("{CLAUDE_RELEASES}/latest"),
                        controller_environment,
                    )?
                    .trim(),
                )?;
                let manifest = self.controller_fetch_text(
                    &format!("{CLAUDE_RELEASES}/{version}/manifest.json"),
                    controller_environment,
                )?;
                let manifest: Value = serde_json::from_str(&manifest)
                    .context("Claude release manifest is invalid JSON")?;
                let checksum = manifest
                    .get("platforms")
                    .and_then(|platforms| platforms.get(&platform_name))
                    .and_then(|platform| platform.get("checksum"))
                    .and_then(Value::as_str)
                    .context("Claude manifest has no checksum for the target platform")?;
                validate_digest(checksum, DigestAlgorithm::Sha256)?;
                Ok(RemoteRelease {
                    url: format!("{CLAUDE_RELEASES}/{version}/{platform_name}/claude"),
                    digest: checksum.to_ascii_lowercase(),
                    algorithm: DigestAlgorithm::Sha256,
                    asset: "claude".into(),
                    version,
                    platform_name,
                })
            }
            AgentKind::Codex => {
                let platform_name = platform.codex_name()?;
                progress(TaskProgress::pending("Resolving Codex release"));
                let effective =
                    self.controller_effective_url(CODEX_LATEST, controller_environment)?;
                let version = effective
                    .rsplit("/tag/rust-v")
                    .next()
                    .filter(|value| *value != effective)
                    .map(validate_release_name)
                    .transpose()?
                    .context("could not resolve the latest Codex release")?;
                let asset = format!("codex-package-{platform_name}.tar.gz");
                let release_root = format!("{CODEX_RELEASES}/rust-v{version}");
                let checksums = self.controller_fetch_text(
                    &format!("{release_root}/codex-package_SHA256SUMS"),
                    controller_environment,
                )?;
                let checksum = checksum_for_asset(&checksums, &asset)
                    .context("Codex checksum manifest has no target package")?;
                Ok(RemoteRelease {
                    url: format!("{release_root}/{asset}"),
                    digest: checksum,
                    algorithm: DigestAlgorithm::Sha256,
                    asset,
                    version,
                    platform_name,
                })
            }
            AgentKind::Pi => {
                let platform_name = platform.pi_name()?;
                progress(TaskProgress::pending("Resolving Pi release"));
                let effective = self.controller_effective_url(PI_LATEST, controller_environment)?;
                let version = effective
                    .rsplit("/tag/v")
                    .next()
                    .filter(|value| *value != effective)
                    .map(validate_release_name)
                    .transpose()?
                    .context("could not resolve the latest Pi release")?;
                let asset = format!("pi-{platform_name}.tar.gz");
                let release_root = format!("{PI_RELEASES}/v{version}");
                let checksums = self.controller_fetch_text(
                    &format!("{release_root}/SHA256SUMS"),
                    controller_environment,
                )?;
                let checksum = checksum_for_asset(&checksums, &asset)
                    .context("Pi checksum manifest has no target package")?;
                Ok(RemoteRelease {
                    url: format!("{release_root}/{asset}"),
                    digest: checksum,
                    algorithm: DigestAlgorithm::Sha256,
                    asset,
                    version,
                    platform_name,
                })
            }
            AgentKind::OpenCode => {
                let platform_name = platform.opencode_name()?;
                progress(TaskProgress::pending("Resolving OpenCode release"));
                let latest = self.controller_fetch_text(
                    &format!("{NPM_REGISTRY}/opencode-ai/latest"),
                    controller_environment,
                )?;
                let latest: Value = serde_json::from_str(&latest)
                    .context("the OpenCode registry entry is invalid JSON")?;
                let version = validate_release_name(
                    latest
                        .get("version")
                        .and_then(Value::as_str)
                        .context("the OpenCode registry entry names no version")?,
                )?;
                let package = format!("opencode-{platform_name}");
                let manifest = self.controller_fetch_text(
                    &format!("{NPM_REGISTRY}/{package}/{version}"),
                    controller_environment,
                )?;
                let manifest: Value = serde_json::from_str(&manifest)
                    .context("the OpenCode package manifest is invalid JSON")?;
                let (url, digest, algorithm) = registry_distribution(&manifest)?;
                Ok(RemoteRelease {
                    asset: format!("{package}-{version}.tgz"),
                    url,
                    digest,
                    algorithm,
                    version,
                    platform_name,
                })
            }
            AgentKind::Agy => {
                let platform_name = platform.agy_name()?;
                progress(TaskProgress::pending("Resolving Agy release"));
                let manifest = self.controller_fetch_text(
                    &format!("{AGY_MANIFESTS}/{platform_name}.json"),
                    controller_environment,
                )?;
                let manifest: Value = serde_json::from_str(&manifest)
                    .context("Agy release manifest is invalid JSON")?;
                let (version, url, digest) = agy_release_manifest(&manifest)?;
                let asset = url
                    .rsplit('/')
                    .next()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("agy.tar.gz")
                    .to_string();
                Ok(RemoteRelease {
                    asset,
                    url,
                    digest,
                    algorithm: DigestAlgorithm::Sha512,
                    version,
                    platform_name,
                })
            }
            // An ordinary terminal is whatever shell the machine already has.
            kind => bail!("{kind} has no downloadable agent runtime"),
        }
    }

    fn controller_download_environment(
        &self,
        target: &Target,
        environment: &[(String, String)],
    ) -> Vec<(String, String)> {
        if matches!(target.transport, Transport::Local) {
            return environment.to_vec();
        }
        let tunnel = self
            .host_reverse_tunnels
            .get(&target.id)
            .map(String::as_str)
            .unwrap_or(&self.reverse_tunnel);
        Self::map_controller_proxy_environment(environment, tunnel)
    }

    fn controller_environment_for_config(config: &Config, host: &str) -> Vec<(String, String)> {
        let environment = config.environment_for(host).unwrap_or_default();
        Self::map_controller_proxy_environment(&environment, config.reverse_tunnel_for(host))
    }

    fn map_controller_proxy_environment(
        environment: &[(String, String)],
        tunnel: &str,
    ) -> Vec<(String, String)> {
        let Some((remote_port, local_host, local_port)) = parse_reverse_tunnel(tunnel) else {
            return environment.to_vec();
        };
        let remote_loopback = format!("127.0.0.1:{remote_port}");
        let remote_localhost = format!("localhost:{remote_port}");
        let local_endpoint = format!("{local_host}:{local_port}");
        environment
            .iter()
            .map(|(name, value)| {
                let value = if name.to_ascii_uppercase().ends_with("_PROXY") {
                    value
                        .replace(&remote_loopback, &local_endpoint)
                        .replace(&remote_localhost, &local_endpoint)
                } else {
                    value.clone()
                };
                (name.clone(), value)
            })
            .collect()
    }

    fn controller_fetch_text(&self, url: &str, environment: &[(String, String)]) -> Result<String> {
        #[cfg(feature = "controller")]
        {
            crate::http::fetch_text(url, environment)
                .with_context(|| format!("failed to download {url} on the controller"))
        }
        #[cfg(not(feature = "controller"))]
        {
            let _ = (url, environment);
            bail!("agent downloads require the controller feature")
        }
    }

    fn controller_effective_url(
        &self,
        url: &str,
        environment: &[(String, String)],
    ) -> Result<String> {
        #[cfg(feature = "controller")]
        {
            crate::http::effective_url(url, environment)
                .with_context(|| format!("failed to resolve {url} on the controller"))
        }
        #[cfg(not(feature = "controller"))]
        {
            let _ = (url, environment);
            bail!("agent downloads require the controller feature")
        }
    }

    fn controller_download_verified(
        &self,
        release: &RemoteRelease,
        destination: &Path,
        environment: &[(String, String)],
        progress_label: &str,
        progress: &mut impl FnMut(TaskProgress),
    ) -> Result<()> {
        let RemoteRelease {
            url,
            digest: expected,
            algorithm,
            ..
        } = release;
        let algorithm = *algorithm;
        if destination.is_file()
            && digest_file(destination, algorithm).is_ok_and(|digest| &digest == expected)
        {
            return Ok(());
        }
        let parent = destination
            .parent()
            .context("controller download path has no parent")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        let download_id = DOWNLOAD_COUNTER.fetch_add(1, Ordering::Relaxed);
        let partial =
            destination.with_extension(format!("partial-{}-{download_id}", std::process::id()));
        let result = controller_download(url, &partial, environment, |completed, total| {
            progress(TaskProgress::bytes(progress_label, completed, total));
        })
        .with_context(|| format!("failed to download {url} on the controller"));
        if let Err(error) = result {
            let _ = fs::remove_file(&partial);
            return Err(error);
        }
        let actual = digest_file(&partial, algorithm)?;
        if &actual != expected {
            let _ = fs::remove_file(&partial);
            bail!("download checksum mismatch: expected {expected}, got {actual}");
        }
        if destination.exists() {
            fs::remove_file(destination).with_context(|| {
                format!("failed to replace stale cache {}", destination.display())
            })?;
        }
        fs::rename(&partial, destination).with_context(|| {
            format!(
                "failed to move verified download into {}",
                destination.display()
            )
        })?;
        Ok(())
    }

    /// Hand a machine a runtime that is a directory rather than a file. The
    /// package goes across whole and is unpacked there by the same script the
    /// machine would have run had it fetched the package itself, so a runtime
    /// ends up in the same place either way.
    fn upload_runtime_bundle(
        &self,
        target: &Target,
        kind: AgentKind,
        archive: &Path,
        version: &str,
    ) -> Result<()> {
        let Transport::Ssh { alias } = &target.transport else {
            return Ok(());
        };
        let remote_home = self.remote_home(target)?;
        let staging_dir = format!("{remote_home}/.cache/muxloom/install");
        let payload = format!("{staging_dir}/{}.package", kind.as_str());
        let prepare = format!("mkdir -p {}", shell_quote(&staging_dir));
        let output = self.run_shell(target, &prepare, false)?;
        ensure_success(&output, "prepare remote install directory")?;
        self.scp_to(alias, archive, &payload)?;
        let script = login_shell_command(&remote_unpack_script(kind, &payload, version));
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, &format!("unpack {kind} on {}", target.label))?;
        Ok(())
    }

    fn upload_runtime_binary(
        &self,
        target: &Target,
        local_binary: &Path,
        executable_name: &str,
    ) -> Result<()> {
        let Transport::Ssh { alias } = &target.transport else {
            return Ok(());
        };
        let remote_home = self.remote_home(target)?;
        let remote_dir = format!("{remote_home}/.local/bin");
        let staging = format!("{remote_home}/.cache/muxloom/install/{executable_name}.tmp");
        let bundle_dir = format!("{remote_home}/.local/share/muxloom/{executable_name}");
        let prepare = format!(
            "mkdir -p {} {} {} {}",
            shell_quote(&remote_dir),
            shell_quote(&format!("{remote_home}/.cache/muxloom/install")),
            shell_quote(&bundle_dir),
            shell_quote(&format!("{bundle_dir}/codex-resources"))
        );
        let output = self.run_shell(target, &prepare, false)?;
        ensure_success(&output, "prepare remote install directory")?;
        self.scp_to(alias, local_binary, &staging)?;
        let destination = if executable_name == "codex" {
            format!("{bundle_dir}/codex")
        } else {
            format!("{remote_dir}/{executable_name}")
        };
        let install = format!(
            "chmod 755 {} && mv -f {} {}",
            shell_quote(&staging),
            shell_quote(&staging),
            shell_quote(&destination)
        );
        let output = self.run_shell(target, &install, false)?;
        ensure_success(&output, "activate uploaded runtime")?;
        if executable_name == "codex" {
            for resource in ["bwrap", "rg"] {
                let Some(local_resource) = find_codex_resource(local_binary, resource) else {
                    continue;
                };
                let staging_resource =
                    format!("{remote_home}/.cache/muxloom/install/{resource}.tmp");
                self.scp_to(alias, &local_resource, &staging_resource)?;
                let destination_resource = format!("{bundle_dir}/codex-resources/{resource}");
                let activate = format!(
                    "chmod 755 {} && mv -f {} {}",
                    shell_quote(&staging_resource),
                    shell_quote(&staging_resource),
                    shell_quote(&destination_resource)
                );
                let output = self.run_shell(target, &activate, false)?;
                ensure_success(&output, "activate Codex runtime resource")?;
            }
            let link = format!(
                "ln -sfn {} {}",
                shell_quote(&destination),
                shell_quote(&format!("{remote_dir}/codex"))
            );
            let output = self.run_shell(target, &link, false)?;
            ensure_success(&output, "link uploaded Codex runtime")?;
        }
        Ok(())
    }

    fn sync_local_config_files(&self, target: &Target, files: &[String]) -> Result<usize> {
        let Transport::Ssh { alias } = &target.transport else {
            return Ok(0);
        };
        let local_home = crate::config::home_dir_option()
            .context("HOME is unavailable while syncing local config")?;
        let remote_home = self.remote_home(target)?;
        let staging_dir = format!("{remote_home}/.cache/muxloom/install");
        let mut synced = 0;
        for (index, configured) in files.iter().enumerate() {
            let local_path = expand_home_path(configured, &local_home);
            if !local_path.is_file() {
                debug::log(
                    "install",
                    format!("skip missing local config {}", local_path.display()),
                );
                continue;
            }
            let relative = local_path.strip_prefix(&local_home).with_context(|| {
                format!(
                    "config sync path must be inside HOME: {}",
                    local_path.display()
                )
            })?;
            let remote_path = Path::new(&remote_home).join(relative);
            let remote_path = remote_path.to_string_lossy().to_string();
            let parent = Path::new(&remote_path)
                .parent()
                .context("config sync destination has no parent")?
                .to_string_lossy()
                .to_string();
            let staging = format!("{staging_dir}/config-{index}.tmp");
            let prepare = format!(
                "mkdir -p {} {}; if [ -f {} ]; then cp -p {} {}.muxloom-backup-$(date +%Y%m%d-%H%M%S); fi",
                shell_quote(&staging_dir),
                shell_quote(&parent),
                shell_quote(&remote_path),
                shell_quote(&remote_path),
                shell_quote(&remote_path),
            );
            let output = self.run_shell(target, &prepare, false)?;
            ensure_success(&output, "prepare config sync")?;
            self.scp_to(alias, &local_path, &staging)?;
            let activate = format!(
                "chmod 600 {} && mv -f {} {}",
                shell_quote(&staging),
                shell_quote(&staging),
                shell_quote(&remote_path)
            );
            let output = self.run_shell(target, &activate, false)?;
            ensure_success(&output, "activate synced config")?;
            synced += 1;
        }
        Ok(synced)
    }

    /// Run `muxloomd register` on the target, wiring every agent's own control
    /// surface there to the muxloomd that actually runs on it. Idempotent, and
    /// safe to run even where the target's muxloomd is older and has no
    /// `register` subcommand: finding nothing to run is reported but is not a
    /// failure, so the install that asked for it still completes.
    fn register_target_agents(&self, target: &Target) -> Result<()> {
        let Transport::Ssh { .. } = &target.transport else {
            return Ok(());
        };
        let script = r#"found=xroot="${{XDG_DATA_HOME:-$HOME/.local/share}}/muxloom/bin/muxloomd"
if command -v muxloomd >/dev/null 2>&1; then found="$(command -v muxloomd)";
elif [ -x "$xroot" ]; then found="$xroot";
elif [ -x "$HOME/.local/bin/muxloomd" ]; then found="$HOME/.local/bin/muxloomd";
fi
if [ -z "$found" ]; then exit 69; fi
"$found" register"#
            .to_string();
        let output = self.run_shell(target, &login_shell_command(&script), false)?;
        ensure_success(&output, "register target agents")
    }

    pub fn remote_home(&self, target: &Target) -> Result<String> {
        let output = self.run_shell(target, "printf '%s\\n' \"$HOME\"", false)?;
        ensure_success(&output, "resolve remote home")?;
        let home = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if home.is_empty() {
            bail!("target returned an empty HOME");
        }
        Ok(home)
    }

    fn scp_to(&self, alias: &str, local_path: &Path, remote_path: &str) -> Result<()> {
        let control_path = ssh_control_path();
        let output = Command::new("scp")
            .args([
                "-q",
                "-o",
                "BatchMode=yes",
                "-o",
                &format!("ConnectTimeout={}", self.ssh_connect_timeout_secs),
                "-o",
                "ControlMaster=auto",
                "-o",
                SSH_CONTROL_PERSIST_OPTION,
                "-o",
                SSH_SERVER_ALIVE_INTERVAL_OPTION,
                "-o",
                SSH_SERVER_ALIVE_COUNT_OPTION,
                "-o",
                SSH_CONNECTION_ATTEMPTS_OPTION,
                "-o",
                &format!("ControlPath={control_path}"),
            ])
            .arg(local_path)
            .arg(format!("{alias}:{}", shell_quote(remote_path)))
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("failed to upload {}", local_path.display()))?;
        ensure_success(&output, "upload runtime file")
    }

    fn scp_from(&self, alias: &str, remote_path: &str, local_path: &Path) -> Result<()> {
        let control_path = ssh_control_path();
        let output = Command::new("scp")
            .args([
                "-q",
                "-o",
                "BatchMode=yes",
                "-o",
                &format!("ConnectTimeout={}", self.ssh_connect_timeout_secs),
                "-o",
                "ControlMaster=auto",
                "-o",
                SSH_CONTROL_PERSIST_OPTION,
                "-o",
                SSH_SERVER_ALIVE_INTERVAL_OPTION,
                "-o",
                SSH_SERVER_ALIVE_COUNT_OPTION,
                "-o",
                SSH_CONNECTION_ATTEMPTS_OPTION,
                "-o",
                &format!("ControlPath={control_path}"),
            ])
            .arg(format!("{alias}:{}", shell_quote(remote_path)))
            .arg(local_path)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("failed to download {remote_path}"))?;
        ensure_success(&output, "download remote file")
    }

    /// The newest `lines` rows of a session as a reader lays them out, ending
    /// `offset_from_bottom` rows above the last row anything was drawn on.
    ///
    /// [`Self::capture_page`] counts from the bottom of the grid, which is
    /// the unit an attached emulator scrolls in and the wrong one for reading:
    /// a program that paints the top of a tall pane leaves a page counted
    /// from the bottom holding only the blanks under it. This asks the daemon
    /// to count from the drawing instead, and to answer off the live screen
    /// when that holds the whole page — see
    /// [`crate::daemon_protocol::DaemonRequest::ReadHistory`].
    pub fn screen_page(
        &self,
        target: &Target,
        session_id: &str,
        offset_from_bottom: usize,
        lines: usize,
    ) -> Result<ScreenRead> {
        validate_session_id(session_id)?;
        let lines = lines.max(1);
        if is_daemon_session_id(session_id) {
            let history = self.bridges.read_screen_page(
                target,
                session_id.into(),
                offset_from_bottom,
                lines,
            )?;
            return Ok(ScreenRead {
                text: String::from_utf8_lossy(&history.bytes)
                    .trim_end()
                    .to_string(),
                offset_from_bottom: history.offset_from_bottom,
                total_rows: history.total_lines,
                // A daemon too old to say whether it reached the start reads
                // as one that did not, which is the reading that keeps a
                // caller paging rather than the one that stops it short.
                reached_start: history.reached_start,
                alternate_screen: history.alternate_screen,
            });
        }
        let page = self.capture_page(target, session_id, offset_from_bottom, lines, 0, 0)?;
        Ok(ScreenRead {
            total_rows: page.history_size + page.pane_height,
            reached_start: !page.more_history,
            alternate_screen: false,
            offset_from_bottom: page.offset_from_bottom,
            text: page.text,
        })
    }

    pub fn capture_page(
        &self,
        target: &Target,
        session_id: &str,
        offset_from_bottom: usize,
        lines: usize,
        _width: u16,
        _height: u16,
    ) -> Result<HistoryPage> {
        validate_session_id(session_id)?;
        let lines = lines.max(1);
        if is_daemon_session_id(session_id) {
            // Pages are for looking at, so they are asked for as rendered rows:
            // the same unit tmux captures in, and the one an attached emulator
            // scrolls through.
            let history = self.bridges.read_history(
                target,
                session_id.into(),
                offset_from_bottom,
                lines,
                true,
            )?;
            let pane_height = usize::from(history.rows);
            return Ok(HistoryPage {
                text: String::from_utf8_lossy(&history.bytes)
                    .trim_end()
                    .to_string(),
                history_size: history.total_lines.saturating_sub(pane_height),
                pane_height,
                pane_width: usize::from(history.columns),
                offset_from_bottom: history.offset_from_bottom,
                rendered: history.rendered,
                // A rendered page is replayed only as deep as it was asked to
                // go, so reaching the offset that was asked for says nothing
                // about the log ending there; falling short of it does. Neither
                // does reading the log from the beginning leave anything above,
                // however far the page was asked to reach — without that the
                // size a page reports is never a boundary and the view scrolls
                // off the top of a session that has already been read whole.
                more_history: history.rendered
                    && !history.reached_start
                    && history.offset_from_bottom >= offset_from_bottom,
            });
        }
        // Derive capture coordinates from the pane's actual height. History
        // reads must never resize the tmux window: doing so races the attached
        // PTY and produces the familiar vertical-bar/dot resize artifacts.
        let pane_height = tmux_in_utf8(&[
            "tmux",
            "display-message",
            "-p",
            "-t",
            session_id,
            "#{pane_height}",
        ]);
        let history_size = tmux_in_utf8(&[
            "tmux",
            "display-message",
            "-p",
            "-t",
            session_id,
            "#{history_size}",
        ]);
        let pane_width = tmux_in_utf8(&[
            "tmux",
            "display-message",
            "-p",
            "-t",
            session_id,
            "#{pane_width}",
        ]);
        let capture = tmux_in_utf8(&["tmux", "capture-pane", "-p", "-e", "-t", session_id]);
        let script = format!(
            "history_size=$({history_size}) || exit $?; \
             pane_height=$({pane_height}) || exit $?; \
             pane_width=$({pane_width}) || exit $?; \
             offset={offset_from_bottom}; \
             if [ \"$offset\" -gt \"$history_size\" ]; then offset=$history_size; fi; \
             printf '__AD_INFO__%s\\t%s\\t%s\\t%s\\n' \"$history_size\" \"$pane_height\" \"$pane_width\" \"$offset\"; \
             start=$((-{lines} - offset)); \
             end=$((pane_height - 1 - offset)); \
             {capture} -S \"$start\" -E \"$end\""
        );
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "capture recap")?;
        parse_history_page(&String::from_utf8_lossy(&output.stdout), offset_from_bottom)
    }

    pub fn tcp_listener_ports(&self, target: &Target) -> Result<Vec<u16>> {
        self.bridges.tcp_listener_ports(target)
    }

    /// The newest `lines` rows the session actually drew.
    ///
    /// A page is anchored to the bottom of the emulator's screen, so asking for
    /// fewer rows than the pane is tall lands entirely among the rows below a
    /// short session's output — a recap of a command that printed one line came
    /// back as a screen's worth of blanks. Reach past the pane once that has
    /// happened and keep the rows something was drawn on.
    pub fn capture(&self, target: &Target, session_id: &str, lines: usize) -> Result<String> {
        let lines = lines.max(1);
        let page = self.capture_page(target, session_id, 0, lines, 80, 24)?;
        let deep = lines.saturating_add(page.pane_height);
        let page = if deep > lines && drawn_rows(&page.text).len() < lines {
            self.capture_page(target, session_id, 0, deep, 80, 24)?
        } else {
            page
        };
        Ok(newest_drawn_rows(&page.text, lines))
    }

    /// What a tmux-hosted agent is doing, read off the pane's state the way
    /// the daemon reads a session it owns off the bytes: the title the agent
    /// writes, sampled twice a moment apart so a spinner or a blink can be
    /// told from a title left standing; whether the cursor is shown; and
    /// whether anything came out of the pane in the last couple of seconds.
    /// The screen is captured too, but only for the recap and for the words
    /// of the question once the state says one is being asked.
    pub fn inspect_agent(
        &self,
        target: &Target,
        session_id: &str,
        kind: AgentKind,
    ) -> Result<(bool, Option<String>, Option<String>)> {
        validate_session_id(session_id)?;
        if is_daemon_session_id(session_id) {
            return Ok((false, None, None));
        }
        let sample = tmux_in_utf8(&[
            "tmux",
            "display-message",
            "-p",
            "-t",
            session_id,
            PANE_SAMPLE_FORMAT,
        ]);
        let capture = tmux_in_utf8(&["tmux", "capture-pane", "-p", "-S", "-200", "-t", session_id]);
        let script =
            format!("{sample}; sleep {PANE_SAMPLE_GAP_SECS}; {sample}; date +%s; {capture}");
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "inspect agent state")?;
        let output = String::from_utf8_lossy(&output.stdout);
        let mut lines = output.splitn(4, '\n');
        let first = lines.next().and_then(parse_pane_sample);
        let second = lines.next().and_then(parse_pane_sample);
        let now = lines
            .next()
            .and_then(|line| line.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let screen = lines.next().unwrap_or_default();
        let status = match (first, second) {
            (Some(first), Some(second)) => tmux_pane_status(kind, &first, &second, now),
            _ => Status::Idle,
        };
        let attention = (status == Status::Waiting)
            .then(|| dialog_question(screen).unwrap_or_else(|| WAITING_FOR_INPUT.to_string()));
        let working = status == Status::Working;
        let recap = extract_recap(kind, screen);
        debug::log(
            "activity",
            format!(
                "target={} session={} kind={} working={} attention={}",
                target.id,
                session_id,
                kind,
                working,
                attention.as_deref().unwrap_or("-")
            ),
        );
        Ok((working, attention, recap))
    }

    /// The same word put to one machine's captures in one round: the ones
    /// written most recently, or all of them when `deep`.
    ///
    /// Only daemon sessions are in here, which is what the caller was walking
    /// anyway: a tmux session is not in the daemon's maps and is still searched
    /// one at a time, by id, through [`Self::search_history`].
    pub fn search_history_all(
        &self,
        target: &Target,
        query: &str,
        max_matches: usize,
        deep: bool,
    ) -> Result<HistorySweep> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(HistorySweep {
                hits: Vec::new(),
                searched: 0,
                skipped: 0,
            });
        }
        let (hits, searched, skipped) =
            self.bridges
                .search_history_all(target, query, max_matches.clamp(1, 50), deep)?;
        Ok(HistorySweep {
            hits: hits
                .into_iter()
                .map(|hit| HistorySearchHit {
                    session_id: hit.session_id,
                    label: hit.label,
                    matches: hit
                        .matches
                        .into_iter()
                        .map(|item| HistoryMatch {
                            recap: item.recap,
                            line_number: item.line_number,
                            text: item.text,
                        })
                        .collect(),
                })
                .collect(),
            searched,
            skipped,
        })
    }

    pub fn search_history(
        &self,
        target: &Target,
        session_id: &str,
        query: &str,
        max_matches: usize,
    ) -> Result<Vec<HistoryMatch>> {
        validate_session_id(session_id)?;
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let max_matches = max_matches.clamp(1, 50);
        if is_daemon_session_id(session_id) {
            return Ok(self
                .bridges
                .search_history(target, session_id.into(), query.into(), max_matches)?
                .into_iter()
                .map(|item| HistoryMatch {
                    recap: item.recap,
                    line_number: item.line_number,
                    text: item.text,
                })
                .collect());
        }
        let recap = tmux_in_utf8(&["tmux", "capture-pane", "-p", "-J", "-t", session_id]);
        let history = tmux_in_utf8(&[
            "tmux",
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-",
            "-t",
            session_id,
        ]);
        let awk_program = r#"BEGIN { term_count = split(tolower(q), terms, /[[:space:]]+/) }
{
    lowered = tolower($0)
    matched = 1
    for (term = 1; term <= term_count; term++) {
        if (terms[term] != "" && index(lowered, terms[term]) == 0) {
            matched = 0
            break
        }
    }
    if (matched) {
        slot = found % limit
        numbers[slot] = NR
        lines[slot] = $0
        found++
    }
}
END {
    start = found > limit ? found - limit : 0
    for (item = start; item < found; item++) {
        slot = item % limit
        printf "%s%d\t%s\n", prefix, numbers[slot], lines[slot]
    }
}"#;
        let awk_recap = shell_join(&[
            "awk",
            "-v",
            &format!("q={query}"),
            "-v",
            "prefix=__AD_RECAP__",
            "-v",
            &format!("limit={max_matches}"),
            awk_program,
        ]);
        let awk_history = shell_join(&[
            "awk",
            "-v",
            &format!("q={query}"),
            "-v",
            "prefix=__AD_HISTORY__",
            "-v",
            &format!("limit={max_matches}"),
            awk_program,
        ]);
        let script = format!("{recap} | {awk_recap}; {history} | {awk_history}");
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "search agent history")?;
        Ok(parse_history_matches(&String::from_utf8_lossy(
            &output.stdout,
        )))
    }

    pub fn list_directory(&self, target: &Target, path: &str) -> Result<DirectoryListing> {
        let path = if path.trim().is_empty() { "." } else { path };
        if !self.bridge_recently_failed(&target.id) {
            match self.bridges.list_directory(target, path.into()) {
                Ok(listing) => return Ok(listing),
                Err(error) if self.bridges.is_connected(&target.id) => return Err(error),
                Err(_) => self.mark_bridge_failed(&target.id),
            }
        }
        let script = format!(
            "cd {} && pwd -P && find -L . -mindepth 1 -maxdepth 1 -type d -print0",
            shell_quote(path)
        );
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "list directory")?;
        parse_directory_listing(&output.stdout)
    }

    pub fn list_files(&self, target: &Target, path: &str) -> Result<FileListing> {
        let path = if path.trim().is_empty() { "." } else { path };
        if !self.bridge_recently_failed(&target.id) {
            match self.bridges.list_files(target, path.into()) {
                Ok(listing) => return Ok(listing),
                Err(error) if self.bridges.is_connected(&target.id) => return Err(error),
                Err(_) => self.mark_bridge_failed(&target.id),
            }
        }
        // Size and modification time come from a single stat so the browser can
        // tell that an open file changed without paying a second call per entry.
        // Link entries report what they resolve to (test follows links), with the
        // kind letter upper-cased so the browser can still mark them as links:
        // d/D directory, f/F regular file, o/O anything else or a broken link.
        let collect = r#"for entry do
            if [ -L "$entry" ]; then link=1; else link=0; fi
            if [ -d "$entry" ]; then kind=d; size=0; mtime=0;
            elif [ -f "$entry" ]; then
                kind=f
                meta=$(stat -c '%s %Y' -- "$entry" 2>/dev/null || stat -f '%z %m' "$entry" 2>/dev/null)
                case "$meta" in
                    *' '*) size=${meta%% *}; mtime=${meta##* } ;;
                    *) size=$(wc -c < "$entry" | tr -d '[:space:]'); mtime=0 ;;
                esac
            else kind=o; size=0; mtime=0; fi
            if [ "$link" = 1 ]; then
                case "$kind" in d) kind=D ;; f) kind=F ;; *) kind=O ;; esac
            fi
            name=${entry#./}
            printf '%s\0%s\0%s\0%s\0' "$kind" "$size" "$mtime" "$name"
        done"#;
        let find = shell_join(&[
            "find",
            ".",
            "-mindepth",
            "1",
            "-maxdepth",
            "1",
            "-exec",
            "sh",
            "-c",
            collect,
            "sh",
            "{}",
            "+",
        ]);
        let script = format!(
            "cd {} && printf '%s\\0' \"$(pwd -P)\" && {find}",
            shell_quote(path)
        );
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "list files")?;
        parse_file_listing(&output.stdout)
    }

    pub fn search_files(&self, target: &Target, root: &str, pattern: &str) -> Result<FileListing> {
        const MAX_VISITED: usize = 100_000;
        const MAX_RESULTS: usize = 2_000;

        let root_listing = self.list_files(target, root)?;
        let canonical_root = root_listing.path.clone();
        let mut directories = VecDeque::<String>::new();
        let mut listing = Some(root_listing);
        let mut results = Vec::new();
        let mut visited = 0usize;
        // The walk gives up on huge trees rather than running forever, and the
        // caller has to be able to say so instead of showing a partial answer
        // as if it were the whole one.
        let mut truncated = false;

        loop {
            let current = if let Some(listing) = listing.take() {
                listing
            } else if let Some(path) = directories.pop_front() {
                match self.list_files(target, &path) {
                    Ok(listing) => listing,
                    Err(error) => {
                        debug::log(
                            "files",
                            format!("recursive search skipped {path}: {error:#}"),
                        );
                        continue;
                    }
                }
            } else {
                break;
            };

            for mut entry in current.entries {
                visited += 1;
                if visited > MAX_VISITED || results.len() >= MAX_RESULTS {
                    truncated = true;
                    break;
                }
                match entry.kind {
                    // Links are not descended into: a link back up the tree
                    // would make the walk loop until the visit budget runs out.
                    FileEntryKind::Directory if !entry.symlink => directories.push_back(entry.path),
                    FileEntryKind::File | FileEntryKind::Symlink | FileEntryKind::Other
                        if filename_matches_pattern(&entry.name, pattern) =>
                    {
                        entry.name = relative_search_path(&canonical_root, &entry.path);
                        results.push(entry);
                    }
                    _ => {}
                }
            }
            if visited > MAX_VISITED || results.len() >= MAX_RESULTS {
                truncated = true;
                break;
            }
        }
        results.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(FileListing {
            truncated,
            path: canonical_root,
            entries: results,
        })
    }

    pub fn preview_file(&self, target: &Target, path: &str) -> Result<FilePreview> {
        // One round trip covers most files. Anything larger comes back flagged
        // and is completed over the chunked file stream, so a preview shows the
        // whole file while no single frame carries more than this.
        const FIRST_READ: u64 = 1024 * 1024;
        let limit = PREVIEW_BYTE_LIMIT;
        if !self.bridge_recently_failed(&target.id) {
            match self
                .bridges
                .preview_file(target, path.into(), FIRST_READ as usize)
            {
                Ok(preview) => return Ok(self.complete_preview(target, path, preview)),
                Err(error) if self.bridges.is_connected(&target.id) => return Err(error),
                Err(_) => self.mark_bridge_failed(&target.id),
            }
        }
        let output = self.run_shell(target, &preview_script(path, limit, false), false)?;
        ensure_success(&output, "preview file")?;
        parse_file_preview(&output.stdout)
    }

    /// The tail of a file under watch. A watch is `tail -f`, but a preview
    /// always begins at byte 0; for a file larger than [`PREVIEW_BYTE_LIMIT`]
    /// that would replay the same head forever while appended lines never
    /// appear. The metadata comes from the preview path and only the last
    /// `window` bytes are transferred, so the link carries a bounded amount and
    /// the pane shows the newest lines.
    pub fn preview_file_tail(
        &self,
        target: &Target,
        path: &str,
        window: u64,
    ) -> Result<FilePreview> {
        if !self.bridge_recently_failed(&target.id) {
            match self
                .bridges
                .preview_file(target, path.into(), WATCH_METADATA_BYTES)
            {
                Ok(metadata) => return self.tail_preview(target, path, metadata, window),
                Err(error) if self.bridges.is_connected(&target.id) => return Err(error),
                Err(_) => self.mark_bridge_failed(&target.id),
            }
        }
        let output = self.run_shell(target, &preview_script(path, window, true), false)?;
        ensure_success(&output, "preview file tail")?;
        let mut preview = parse_file_preview(&output.stdout)?;
        // The script flags a body that is not the whole file; for a tail that
        // means the first row on screen is not the file's first row.
        preview.starts_mid_file = preview.truncated;
        preview.truncated = false;
        Ok(preview)
    }

    /// Build a watch preview from a small metadata read: the whole file when it
    /// fits the window, otherwise only its last `window` bytes, read at an
    /// offset so neither the link nor the render thread sees the head.
    fn tail_preview(
        &self,
        target: &Target,
        path: &str,
        metadata: FilePreview,
        window: u64,
    ) -> Result<FilePreview> {
        let mut preview = FilePreview {
            path: path.into(),
            mime: metadata.mime,
            kind: metadata.kind,
            size: metadata.size,
            content: String::new(),
            // A watch shows the end of the file rather than a head cut short,
            // which `starts_mid_file` marks for the panel.
            truncated: false,
            starts_mid_file: false,
        };
        if !matches!(
            preview.kind,
            FilePreviewKind::Text | FilePreviewKind::Markdown
        ) {
            // Media and binary previews carry no body; keep the head preview's
            // own truncation rule so a media watch reads as it did before.
            preview.truncated = preview.size > 1024 * 1024;
            return Ok(preview);
        }
        let (offset, length) = if preview.size > window {
            preview.starts_mid_file = true;
            (preview.size - window, window)
        } else {
            (0, preview.size)
        };
        if length == 0 {
            return Ok(preview);
        }
        let bytes = self
            .bridges
            .read_file_window(target, path.into(), offset, length)?;
        preview.content = String::from_utf8_lossy(&bytes).into_owned();
        Ok(preview)
    }

    /// Pull the rest of a text preview whose first response hit the per-frame
    /// limit. The partial body is dropped rather than joined onto the stream:
    /// the companion decodes lossily, so the length of the string it returned
    /// is not the byte offset it stopped reading at. A failed completion keeps
    /// the partial preview — the reader sees the start of the file and a note —
    /// instead of turning a readable file into an error.
    fn complete_preview(
        &self,
        target: &Target,
        path: &str,
        mut preview: FilePreview,
    ) -> FilePreview {
        if !preview.truncated
            || !matches!(
                preview.kind,
                FilePreviewKind::Text | FilePreviewKind::Markdown
            )
        {
            return preview;
        }
        match self
            .bridges
            .read_file(target, path.into(), PREVIEW_BYTE_LIMIT)
        {
            Ok(bytes) => {
                preview.truncated = bytes.len() as u64 >= PREVIEW_BYTE_LIMIT;
                preview.content = String::from_utf8_lossy(&bytes).into_owned();
            }
            Err(error) => debug::log(
                "runtime",
                format!("preview completion failed for {path}: {error}"),
            ),
        }
        preview
    }

    pub fn download_file(
        &self,
        target: &Target,
        remote_path: &str,
        local_directory: &Path,
    ) -> Result<PathBuf> {
        self.download_file_with_progress(target, remote_path, local_directory, |_| {})
    }

    pub fn download_file_with_progress(
        &self,
        target: &Target,
        remote_path: &str,
        local_directory: &Path,
        mut progress: impl FnMut(u64),
    ) -> Result<PathBuf> {
        let name = Path::new(remote_path)
            .file_name()
            .filter(|name| !name.is_empty())
            .context("selected file has no filename")?;
        fs::create_dir_all(local_directory).with_context(|| {
            format!(
                "failed to create download directory {}",
                local_directory.display()
            )
        })?;
        let destination = unique_destination(local_directory, name);
        let temporary = destination.with_file_name(format!(
            ".{}.muxloom-part-{}",
            name.to_string_lossy(),
            std::process::id()
        ));
        let transfer_result = match &target.transport {
            Transport::Local => {
                let mut source = File::open(remote_path)
                    .with_context(|| format!("failed to open {remote_path}"))?;
                (|| -> Result<()> {
                    let mut output = File::create(&temporary)
                        .with_context(|| format!("failed to create {}", temporary.display()))?;
                    let mut buffer = vec![0; 128 * 1024];
                    let mut transferred = 0u64;
                    loop {
                        let read = source.read(&mut buffer)?;
                        if read == 0 {
                            break;
                        }
                        output.write_all(&buffer[..read])?;
                        transferred = transferred.saturating_add(read as u64);
                        progress(transferred);
                    }
                    output.flush()?;
                    Ok(())
                })()
            }
            Transport::Ssh { alias } => {
                match self.bridges.download_file(
                    target,
                    remote_path.into(),
                    &temporary,
                    &mut progress,
                ) {
                    Ok(()) => Ok(()),
                    Err(error) if self.bridges.is_connected(&target.id) => Err(error),
                    Err(_) => (|| -> Result<()> {
                        let check = format!("test -f {}", shell_quote(remote_path));
                        let output = self.run_shell(target, &check, false)?;
                        ensure_success(&output, "validate remote download")?;
                        self.scp_from(alias, remote_path, &temporary)?;
                        if let Ok(metadata) = fs::metadata(&temporary) {
                            progress(metadata.len());
                        }
                        Ok(())
                    })(),
                }
            }
        };
        if let Err(error) = transfer_result {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        if let Err(error) = fs::rename(&temporary, &destination) {
            let _ = fs::remove_file(&temporary);
            return Err(error).with_context(|| {
                format!(
                    "failed to finalize download {} -> {}",
                    temporary.display(),
                    destination.display()
                )
            });
        }
        Ok(destination)
    }

    pub fn upload_files(
        &self,
        target: &Target,
        local_paths: &[PathBuf],
        remote_directory: &str,
    ) -> Result<Vec<String>> {
        self.upload_files_with_progress(target, local_paths, remote_directory, |_, _, _| {})
    }

    /// Upload while reporting `(name, transferred, size)` as each file goes
    /// across. Only the daemon's own stream can say how far along it is; an scp
    /// or a local copy reports the file once it has landed, so a drop of many
    /// files still moves rather than sits there.
    pub fn upload_files_with_progress(
        &self,
        target: &Target,
        local_paths: &[PathBuf],
        remote_directory: &str,
        mut progress: impl FnMut(&str, u64, u64),
    ) -> Result<Vec<String>> {
        if local_paths.is_empty() {
            bail!("no local files were provided");
        }
        // An upload never replaces what is already there: a dropped file that
        // collides with an existing name lands beside it as "name (1).ext", the
        // same way a download does locally.
        let mut taken: HashSet<String> = HashSet::new();
        let daemon_upload = if matches!(target.transport, Transport::Ssh { .. }) {
            match self.bridges.list_files(target, remote_directory.into()) {
                Ok(listing) => {
                    taken.extend(listing.entries.into_iter().map(|entry| entry.name));
                    true
                }
                Err(error) if self.bridges.is_connected(&target.id) => return Err(error),
                Err(_) => {
                    let check = format!("test -d {}", shell_quote(remote_directory));
                    let output = self.run_shell(target, &check, false)?;
                    ensure_success(&output, "validate upload directory")?;
                    if let Ok(listing) = self.list_files(target, remote_directory) {
                        taken.extend(listing.entries.into_iter().map(|entry| entry.name));
                    }
                    false
                }
            }
        } else {
            let directory = Path::new(remote_directory);
            if !directory.is_dir() {
                bail!("upload directory does not exist: {remote_directory}");
            }
            if let Ok(entries) = fs::read_dir(directory) {
                taken.extend(
                    entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned()),
                );
            }
            false
        };
        let mut uploaded = Vec::new();
        for local_path in local_paths {
            if !local_path.is_file() {
                bail!(
                    "upload source is not a regular file: {}",
                    local_path.display()
                );
            }
            let name = local_path
                .file_name()
                .filter(|name| !name.is_empty())
                .context("upload source has no filename")?
                .to_string_lossy()
                .into_owned();
            // Dropping a file back onto the directory it already lives in is a
            // no-op, not a reason to make a second copy of it.
            let in_place = matches!(target.transport, Transport::Local)
                && fs::canonicalize(local_path).ok()
                    == fs::canonicalize(remote_child_path(remote_directory, &name)).ok();
            let stored = if in_place {
                name.clone()
            } else {
                unique_upload_name(&mut taken, &name)
            };
            let destination = remote_child_path(remote_directory, &stored);
            let size = local_path.metadata().map(|data| data.len()).unwrap_or(0);
            match &target.transport {
                Transport::Local => {
                    let source = fs::canonicalize(local_path).with_context(|| {
                        format!("failed to resolve upload source {}", local_path.display())
                    })?;
                    let destination_path = PathBuf::from(&destination);
                    if !in_place {
                        fs::copy(&source, &destination_path).with_context(|| {
                            format!("failed to upload to {}", destination_path.display())
                        })?;
                    }
                    progress(&stored, size, size);
                }
                Transport::Ssh { .. } if daemon_upload => {
                    self.bridges.upload_file(
                        target,
                        local_path,
                        destination,
                        |transferred, size| progress(&stored, transferred, size),
                    )?;
                }
                Transport::Ssh { alias } => {
                    self.scp_to(alias, local_path, &destination)?;
                    progress(&stored, size, size);
                }
            }
            uploaded.push(stored);
        }
        Ok(uploaded)
    }

    /// Resolve a `$HOME`-relative path against the target's own home directory.
    pub fn home_relative_path(&self, target: &Target, relative: &str) -> Result<String> {
        let home = match target.transport {
            Transport::Local => crate::config::home_dir_option()
                .context("HOME is unavailable while resolving a target path")?
                .to_string_lossy()
                .into_owned(),
            Transport::Ssh { .. } => self.remote_home(target)?,
        };
        Ok(format!(
            "{}/{}",
            home.trim_end_matches('/'),
            relative.trim_start_matches('/')
        ))
    }

    /// Copy a local file onto a target at one exact absolute path, creating the
    /// parent directory first and keeping whatever was already there as a dated
    /// sibling. Unlike [`Runtime::upload_files`] the destination name is chosen
    /// by the caller, which is what restoring an agent transcript needs: the
    /// agent only finds its own history under the name it wrote it as.
    /// Whether a regular file is at `path` on the machine.
    pub fn file_exists(&self, target: &Target, path: &str) -> Result<bool> {
        match &target.transport {
            Transport::Local => Ok(Path::new(path).is_file()),
            Transport::Ssh { .. } => {
                let output =
                    self.run_shell(target, &format!("test -f {}", shell_quote(path)), false)?;
                Ok(output.status.success())
            }
        }
    }

    pub fn place_file(&self, target: &Target, local_path: &Path, remote_path: &str) -> Result<()> {
        let parent = Path::new(remote_path)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .context("destination path has no parent directory")?
            .to_path_buf();
        match &target.transport {
            Transport::Local => {
                // No shell for a machine we are already on: the same three steps
                // as the remote script, done directly.
                let destination = PathBuf::from(remote_path);
                fs::create_dir_all(&parent).with_context(|| {
                    format!("failed to create {} for a restore", parent.display())
                })?;
                if fs::canonicalize(&destination).ok().as_deref()
                    == fs::canonicalize(local_path).ok().as_deref()
                {
                    return Ok(());
                }
                if destination.is_file() {
                    let kept = format!("{remote_path}.muxloom-replaced-{}", unix_seconds());
                    fs::copy(&destination, &kept)
                        .with_context(|| format!("failed to keep the file already at {kept}"))?;
                }
                fs::copy(local_path, &destination)
                    .with_context(|| format!("failed to copy into {}", destination.display()))?;
            }
            Transport::Ssh { alias } => {
                let prepare = format!(
                    "mkdir -p {} && if [ -f {} ]; then cp -p {} {}.muxloom-replaced-$(date +%Y%m%d-%H%M%S); fi",
                    shell_quote(&parent.to_string_lossy()),
                    shell_quote(remote_path),
                    shell_quote(remote_path),
                    shell_quote(remote_path),
                );
                let output = self.run_shell(target, &prepare, false)?;
                ensure_success(&output, "prepare destination directory")?;
                // muxloomd writes through a temp file in the destination
                // directory and renames, so a half-transferred transcript never
                // becomes visible to the agent. scp is the fallback when the
                // daemon is not reachable.
                if let Err(error) =
                    self.bridges
                        .upload_file(target, local_path, remote_path.to_string(), |_, _| {})
                {
                    debug::log(
                        "runtime",
                        format!(
                            "place_file target={} muxloomd upload failed: {error:#}; using scp",
                            target.id
                        ),
                    );
                    self.scp_to(alias, local_path, remote_path)?;
                }
            }
        }
        Ok(())
    }

    pub fn scan_resumes(
        &self,
        target: &Target,
        kind: AgentKind,
        path: &str,
    ) -> Result<Vec<ResumeCandidate>> {
        if !kind.has_native_history() {
            return Ok(Vec::new());
        }
        // The daemon reads the folder's own conversations with the same code
        // it matches sessions to them with: one request, no transcript sent
        // over the wire, nothing run on the machine but muxloomd. The shell
        // scans below are only for a daemon too old to answer this runtime,
        // or a machine muxloom reaches without one.
        if let Ok(Some(threads)) =
            self.bridges
                .list_threads(target, kind, path.to_string(), RESUME_LISTED)
        {
            return Ok(threads
                .into_iter()
                .map(|thread| ResumeCandidate {
                    id: thread.id,
                    kind,
                    source_path: thread.source_path,
                    recap: thread.title,
                    first_message: thread.first_message,
                    last_message: thread.last_message,
                    updated_at: crate::native_history::iso_timestamp(thread.updated_at),
                })
                .collect());
        }
        if kind == AgentKind::OpenCode {
            return self.scan_opencode_resumes(target, path);
        }
        if kind == AgentKind::Agy {
            return self.scan_agy_resumes(target, path);
        }
        let root = match kind {
            AgentKind::Codex => "$HOME/.codex/sessions",
            AgentKind::Claude => "$HOME/.claude/projects",
            AgentKind::Pi => "$HOME/.pi/agent/sessions",
            _ => unreachable!("only a runtime that writes transcripts is scanned for files"),
        };
        let index = if kind == AgentKind::Codex {
            r#"printf '\036INDEX\n'; if [ -f "$HOME/.codex/session_index.jsonl" ]; then cat "$HOME/.codex/session_index.jsonl"; fi;"#
        } else {
            ""
        };
        let query_path = normalize_path(path);
        let collect = r#"query=$1; shift; for file do if grep -F -q -- "$query" "$file"; then printf '\036SESSION\n%s\n' "$file"; sed -n '1,60p' "$file"; tail -n 80 "$file"; fi; done"#;
        let find_args = shell_join(&[
            "-type",
            "f",
            "-name",
            "*.jsonl",
            "-exec",
            "sh",
            "-c",
            collect,
            "sh",
            &query_path,
            "{}",
            "+",
        ]);
        let find = format!("find \"{root}\" {find_args}");
        let script = format!("{index} if [ -d \"{root}\" ]; then {find}; fi");
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "scan resumable sessions")?;
        Ok(parse_resume_candidates(
            kind,
            path,
            &String::from_utf8_lossy(&output.stdout),
        ))
    }

    /// The conversations OpenCode has had in `path`, asked for rather than
    /// found.
    ///
    /// Nothing OpenCode writes is a file muxloom may read: its sessions and its
    /// provider credentials are rows in one store. So this asks OpenCode about
    /// itself, in a single query - see
    /// [`crate::native_history::opencode_query`] - and the answer is the
    /// conversations and nothing else. A machine with no OpenCode on it answers
    /// nothing, which is the same as having no conversations to resume.
    fn scan_opencode_resumes(&self, target: &Target, path: &str) -> Result<Vec<ResumeCandidate>> {
        let query = crate::native_history::opencode_query(crate::native_history::OPENCODE_SCANNED);
        let script = format!(
            "PATH=\"$HOME/.local/bin:$PATH\"; command -v opencode >/dev/null 2>&1 || exit 0; {} </dev/null 2>/dev/null",
            shell_join(&["opencode", "db", "--format", "json", &query])
        );
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "scan resumable sessions")?;
        let normalized_path = normalize_path(path);
        let mut candidates: Vec<ResumeCandidate> =
            crate::native_history::opencode_rows(&String::from_utf8_lossy(&output.stdout))
                .iter()
                .filter_map(|row| parse_opencode_resume(row, &normalized_path))
                .collect();
        candidates.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        candidates.truncate(50);
        Ok(candidates)
    }

    fn scan_agy_resumes(&self, target: &Target, path: &str) -> Result<Vec<ResumeCandidate>> {
        let script = r#"printf '\036HOME\n%s\n' "$HOME"; printf '\036HISTORY\n'; if [ -f "$HOME/.gemini/antigravity-cli/history.jsonl" ]; then cat "$HOME/.gemini/antigravity-cli/history.jsonl"; fi"#;
        let output = self.run_shell(target, script, false)?;
        ensure_success(&output, "scan resumable sessions")?;
        Ok(parse_agy_resumes(
            path,
            &String::from_utf8_lossy(&output.stdout),
        ))
    }

    /// One OpenCode session as a document, asked for by id.
    ///
    /// The other three runtimes keep a transcript file and a backup is that
    /// file copied. OpenCode keeps rows in one store shared by every folder on
    /// the machine, and that same file holds the provider tokens it signs in
    /// with, so copying it is out of the question — what comes back here is
    /// what `opencode export` says about one session and nothing else.
    ///
    /// `Ok(None)` when the machine has no `opencode` on it or the session is
    /// gone: a backup run sweeps every session it knows of, and a machine that
    /// has since dropped the CLI is not an error worth failing the sweep over.
    pub fn export_opencode_session(&self, target: &Target, id: &str) -> Result<Option<Vec<u8>>> {
        // Into a file and read back from there, never straight down a pipe:
        // OpenCode exits the moment it has written the document, and what had
        // not drained from the pipe by then is lost. Every export through one
        // came back cut at a multiple of 64 KiB — a 1 MB conversation as 128
        // KiB of JSON that does not parse — so every OpenCode backup held no
        // messages and a restore would have imported half a document.
        let script = format!(
            "PATH=\"$HOME/.local/bin:$PATH\"; command -v opencode >/dev/null 2>&1 || exit 0; \
             dir=\"$HOME/.cache/muxloom\"; mkdir -p \"$dir\" || exit 1; \
             out=\"$dir/opencode-export-$$.json\"; {} </dev/null >\"$out\" 2>/dev/null; \
             status=$?; cat \"$out\"; rm -f \"$out\"; exit $status",
            shell_join(&["opencode", "export", id])
        );
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "export an opencode session")?;
        if output.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        Ok(Some(output.stdout))
    }

    /// Put an exported document back into OpenCode's store on a machine.
    ///
    /// `opencode import` keeps the session's own id, which is what makes the
    /// restored session resumable by the id the backup recorded, and it files
    /// the session under the folder it is run from — hence the `cd`, because a
    /// session restored into the wrong folder is a session the agent working
    /// there will never be offered.
    ///
    /// The document goes through a staging file under the cache directory
    /// rather than down a pipe, because [`Runtime::place_file`] is the one
    /// tested way muxloom gets bytes onto a machine. It is removed again
    /// whether or not the import worked. Returns where OpenCode says its store
    /// is, for the record of what was written.
    pub fn import_opencode_session(
        &self,
        target: &Target,
        cwd: &str,
        id: &str,
        document: &Path,
    ) -> Result<String> {
        let safe: String = id
            .chars()
            .map(|char| {
                if char.is_ascii_alphanumeric() || matches!(char, '.' | '_' | '-') {
                    char
                } else {
                    '-'
                }
            })
            .collect();
        let staged =
            self.home_relative_path(target, &format!(".cache/muxloom/opencode-{safe}.json"))?;
        self.place_file(target, document, &staged)?;
        // The import runs from the folder the session belongs to, and the
        // staging file is cleaned up before the exit status is honoured so a
        // failed import does not leave someone's conversation lying around.
        let script = format!(
            "PATH=\"$HOME/.local/bin:$PATH\"; command -v opencode >/dev/null 2>&1 || {{ echo \
             'opencode is not installed on this machine, so there is nowhere to put the session \
             back' >&2; exit 127; }}; mkdir -p {cwd} && cd {cwd} && {import} </dev/null \
             >/dev/null 2>&1; status=$?; rm -f {staged}; [ $status -eq 0 ] || exit $status; \
             opencode db path </dev/null 2>/dev/null || true",
            cwd = shell_quote(cwd),
            import = shell_join(&["opencode", "import", &staged]),
            staged = shell_quote(&staged),
        );
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "import an opencode session")?;
        let store = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .rfind(|line| line.starts_with('/'))
            .map(str::to_string);
        match store {
            Some(store) => Ok(store),
            // Older builds may not answer `db path`. The default location is
            // still the truth for all but a machine with XDG_DATA_HOME moved,
            // and this string is a record of what happened, not an address
            // anything reads back.
            None => self.home_relative_path(target, ".local/share/opencode/opencode.db"),
        }
    }

    pub fn kill(&self, target: &Target, session_id: &str) -> Result<()> {
        debug::log(
            "runtime",
            format!("kill target={} session={session_id}", target.id),
        );
        validate_session_id(session_id)?;
        if session_id.starts_with(DAEMON_SESSION_PREFIX) {
            return self.bridges.delete(target, session_id.into());
        }
        let script = shell_join(&["tmux", "kill-session", "-t", session_id]);
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "delete agent session")
    }

    /// Type bytes into a session without attaching a PTY stream, which would
    /// resize the session under any attached terminal.
    pub fn send_input(&self, target: &Target, session_id: &str, bytes: &[u8]) -> Result<()> {
        debug::log(
            "runtime",
            format!(
                "send_input target={} session={session_id} bytes={}",
                target.id,
                bytes.len()
            ),
        );
        validate_session_id(session_id)?;
        if bytes.is_empty() {
            return Ok(());
        }
        if session_id.starts_with(DAEMON_SESSION_PREFIX) {
            return self
                .bridges
                .send_input(target, session_id.into(), bytes.to_vec());
        }
        let hex: Vec<String> = bytes.iter().map(|byte| format!("0x{byte:02x}")).collect();
        let mut command = vec!["tmux", "send-keys", "-t", session_id, "-H"];
        command.extend(hex.iter().map(String::as_str));
        let script = shell_join(&command);
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "send input to agent session")
    }

    /// Name a session where everything that reads its name will see it: on the
    /// daemon's record. A tmux-fallback session has no record to write, and is
    /// named by the dashboard alone, as it always was.
    pub fn set_label(&self, target: &Target, session_id: &str, label: &str) -> Result<()> {
        validate_session_id(session_id)?;
        if !session_id.starts_with(DAEMON_SESSION_PREFIX) {
            bail!("{session_id} is not a muxloomd session, so its name lives on this dashboard");
        }
        self.bridges
            .set_label(target, session_id.into(), label.trim().to_string())
    }

    /// The Agy profiles on a machine, after applying `operation` to them.
    pub fn profiles(
        &self,
        target: &Target,
        operation: &ProfileOperation,
    ) -> Result<Vec<crate::profiles::ProfileInfo>> {
        use crate::daemon_protocol::DaemonRequest;
        let request = match operation {
            ProfileOperation::List => DaemonRequest::ListProfiles { refresh: false },
            ProfileOperation::Refresh => DaemonRequest::ListProfiles { refresh: true },
            ProfileOperation::Create(name) => DaemonRequest::CreateProfile { name: name.clone() },
            ProfileOperation::Rename { from, to } => DaemonRequest::RenameProfile {
                from: from.clone(),
                to: to.clone(),
            },
            ProfileOperation::Delete(name) => DaemonRequest::DeleteProfile { name: name.clone() },
            ProfileOperation::Activate(name) => {
                DaemonRequest::SetActiveProfile { name: name.clone() }
            }
        };
        self.bridges.profiles(target, request)
    }

    /// Move a running root Agy session — together with every live Agy subagent
    /// in its subtree — into another profile without changing what they are:
    /// each session is put down alone and brought back on its own number with
    /// its conversation copied into the new home by the daemon.
    ///
    /// Moving a subagent independently is refused: move its main agent instead
    /// so the whole subtree stays on one account.
    pub fn switch_profile(
        &self,
        request: &LaunchRequest,
        command: &CommandConfig,
        environment: &[(String, String)],
    ) -> Result<String> {
        let session_id = request
            .revive
            .as_deref()
            .filter(|id| id.starts_with(DAEMON_SESSION_PREFIX))
            .context("only a muxloomd session can change profile")?;
        if request.kind != AgentKind::Agy {
            bail!("only Agy sessions have profiles");
        }
        let sessions = self.bridges.list_sessions(&request.target)?;
        if crate::profiles::is_auto(request.profile.as_deref()) {
            return self.switch_profile_to_auto(
                request,
                session_id,
                &sessions,
                command,
                environment,
            );
        }
        let target_profile = crate::profiles::normalize(request.profile.as_deref());
        let plan = plan_profile_switch(&sessions, session_id, target_profile.as_deref())?;

        // Any member already running in `target_profile` with `profile_auto == true`
        // is pinned in place without restarting its process.
        if !plan.move_root
            && let Some(root) = sessions.iter().find(|s| s.id == session_id)
            && root.profile_auto
        {
            let _ = self.bridges.set_session_profile_auto(
                &request.target,
                session_id.to_string(),
                false,
            );
        }
        for child in live_agy_descendants(&sessions, session_id) {
            if crate::profiles::normalize(child.profile.as_deref()) == target_profile
                && child.profile_auto
            {
                let _ =
                    self.bridges
                        .set_session_profile_auto(&request.target, child.id.clone(), false);
            }
        }

        if !plan.move_root && plan.descendants.is_empty() {
            return Ok(session_id.to_string());
        }

        if plan.move_root {
            if request.resume_id.is_none() {
                bail!(
                    "{session_id} has not recorded which conversation it is having yet; \
                     send it a message first so there is a conversation to carry over"
                );
            }
            debug::log(
                "runtime",
                format!(
                    "switch profile target={} session={session_id} profile={} subagents={}",
                    request.target.id,
                    crate::profiles::display(request.profile.as_deref()),
                    plan.descendants.len()
                ),
            );
            self.bridges
                .archive_alone(&request.target, session_id.to_string())?;
            self.launch(request, command, environment)?;
        }

        let mut failures = Vec::new();
        for child in plan.descendants {
            let child_resume = child.thread.clone().or_else(|| child.seed.clone());
            debug::log(
                "runtime",
                format!(
                    "switch subagent profile target={} session={} parent={:?} profile={} thread={:?}",
                    request.target.id,
                    child.id,
                    child.parent,
                    crate::profiles::display(request.profile.as_deref()),
                    child_resume
                ),
            );
            let child_request = LaunchRequest {
                target: request.target.clone(),
                kind: AgentKind::Agy,
                path: child.path.clone(),
                // Empty keeps the record's own label.
                label: String::new(),
                temporary: child.temporary,
                resume_id: child_resume,
                revive: Some(child.id.clone()),
                initial_prompt: None,
                parent: child.parent.clone(),
                powers: child.powers.clone(),
                profile: request.profile.clone(),
            };
            if let Err(error) = self
                .bridges
                .archive_alone(&request.target, child.id.clone())
                .and_then(|()| {
                    self.launch(&child_request, command, environment)
                        .map(|_| ())
                })
            {
                let name = if child.label.trim().is_empty() {
                    child.id.as_str()
                } else {
                    child.label.as_str()
                };
                debug::log(
                    "runtime",
                    format!(
                        "subagent profile switch failed target={} session={}: {error:#}",
                        request.target.id, child.id
                    ),
                );
                failures.push(format!("{name}: {error:#}"));
            }
        }
        if !failures.is_empty() {
            bail!(
                "moved main session to profile {}, but failed to move {} subagent(s): {}",
                crate::profiles::display(request.profile.as_deref()),
                failures.len(),
                failures.join("; ")
            );
        }
        Ok(session_id.to_string())
    }

    fn switch_profile_to_auto(
        &self,
        request: &LaunchRequest,
        session_id: &str,
        sessions: &[crate::daemon_protocol::DaemonSession],
        command: &CommandConfig,
        environment: &[(String, String)],
    ) -> Result<String> {
        let root_record = sessions.iter().find(|s| s.id == session_id);
        if let Some(root) = root_record
            && root.parent.is_some()
        {
            let ancestor = root_ancestor_label(sessions, root);
            let self_name = if root.label.trim().is_empty() {
                root.id.as_str()
            } else {
                root.label.as_str()
            };
            bail!(
                "cannot switch subagent '{self_name}' independently — switch its main agent \
                 '{ancestor}' instead"
            );
        }
        let profiles = self.bridges.profiles(
            &request.target,
            crate::daemon_protocol::DaemonRequest::ListProfiles { refresh: true },
        )?;
        if !crate::profiles::can_load_balance(&profiles) {
            bail!("auto load-balance requires at least two signed-in profiles");
        }
        let profile_healthy = |prof: Option<&str>| -> bool {
            let name = crate::profiles::display(prof);
            profiles.iter().find(|p| p.name == name).is_some_and(|p| {
                p.signed_in
                    && p.usage
                        .as_ref()
                        .and_then(crate::profiles::ProfileUsage::effective_remaining_pct)
                        != Some(0)
            })
        };

        let root_healthy = root_record.is_some_and(|r| profile_healthy(r.profile.as_deref()));
        if root_healthy {
            self.bridges
                .set_session_profile_auto(&request.target, session_id.to_string(), true)?;
        } else {
            if request.resume_id.is_none() {
                bail!(
                    "{session_id} has not recorded which conversation it is having yet; \
                     send it a message first so there is a conversation to carry over"
                );
            }
            self.bridges
                .archive_alone(&request.target, session_id.to_string())?;
            self.launch(request, command, environment)?;
        }

        for child in live_agy_descendants(sessions, session_id) {
            if profile_healthy(child.profile.as_deref()) {
                let _ =
                    self.bridges
                        .set_session_profile_auto(&request.target, child.id.clone(), true);
            } else if let Some(child_resume) = child.thread.clone().or_else(|| child.seed.clone()) {
                let child_request = LaunchRequest {
                    target: request.target.clone(),
                    kind: AgentKind::Agy,
                    path: child.path.clone(),
                    label: String::new(),
                    temporary: child.temporary,
                    resume_id: Some(child_resume),
                    revive: Some(child.id.clone()),
                    initial_prompt: None,
                    parent: child.parent.clone(),
                    powers: child.powers.clone(),
                    profile: Some(crate::profiles::AUTO_PROFILE.to_string()),
                };
                let _ = self
                    .bridges
                    .archive_alone(&request.target, child.id.clone())
                    .and_then(|()| {
                        self.launch(&child_request, command, environment)
                            .map(|_| ())
                    });
            }
        }
        Ok(session_id.to_string())
    }

    pub fn archive(&self, target: &Target, session_id: &str) -> Result<()> {
        debug::log(
            "runtime",
            format!("archive target={} session={session_id}", target.id),
        );
        validate_session_id(session_id)?;
        if session_id.starts_with(DAEMON_SESSION_PREFIX) {
            return self.bridges.archive(target, session_id.into());
        }
        let script = format!(
            "{} && {}",
            shell_join(&[
                "tmux",
                "set-option",
                "-w",
                "-t",
                session_id,
                "remain-on-exit",
                "on",
            ]),
            shell_join(&["tmux", "respawn-pane", "-k", "-t", session_id, "exit 0",])
        );
        let output = self.run_shell(target, &script, false)?;
        ensure_success(&output, "archive agent session")
    }

    pub fn attach(&self, target: &Target, session_id: &str) -> Result<()> {
        validate_session_id(session_id)?;
        let status = match &target.transport {
            Transport::Local => Command::new("tmux")
                .args(["attach-session", "-t", session_id])
                .status()
                .context("failed to run tmux")?,
            Transport::Ssh { alias } => {
                let control_option = format!("ControlPath={}", ssh_control_path());
                Command::new("ssh")
                    .args([
                        "-t",
                        "-o",
                        "BatchMode=yes",
                        "-o",
                        "ControlMaster=auto",
                        "-o",
                        SSH_CONTROL_PERSIST_OPTION,
                        "-o",
                        SSH_SERVER_ALIVE_INTERVAL_OPTION,
                        "-o",
                        SSH_SERVER_ALIVE_COUNT_OPTION,
                        "-o",
                        SSH_CONNECTION_ATTEMPTS_OPTION,
                        "-o",
                        &control_option,
                        alias,
                        "tmux",
                        "attach-session",
                        "-t",
                        session_id,
                    ])
                    .status()
                    .with_context(|| format!("failed to run ssh for {alias}"))?
            }
        };
        if status.success() {
            Ok(())
        } else {
            bail!("attach exited with {status}")
        }
    }

    pub(crate) fn run_shell(
        &self,
        target: &Target,
        script: &str,
        interactive: bool,
    ) -> Result<Output> {
        if let Transport::Ssh { alias } = &target.transport
            && !interactive
            && !self.bridge_recently_failed(&target.id)
        {
            match self.bridges.run_shell(&target.id, alias, script, &[]) {
                Ok(output) => return Ok(output),
                Err(error) => {
                    debug::log(
                        "bridge",
                        format!(
                            "target={} companion unavailable, using legacy ssh temporarily: {error:#}",
                            target.id
                        ),
                    );
                    self.bridge_failures
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(target.id.clone(), Instant::now());
                }
            }
        }
        self.ensure_reverse_tunnel(target)?;
        let mut command = match &target.transport {
            Transport::Local => {
                let mut command = Command::new("sh");
                command.args(["-lc", script]);
                command
            }
            Transport::Ssh { alias } => {
                let mut command = Command::new("ssh");
                let control_path = ssh_control_path();
                let control_option = format!("ControlPath={control_path}");
                command.args([
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    &format!("ConnectTimeout={}", self.ssh_connect_timeout_secs),
                    "-o",
                    "ControlMaster=auto",
                    "-o",
                    SSH_CONTROL_PERSIST_OPTION,
                    "-o",
                    SSH_SERVER_ALIVE_INTERVAL_OPTION,
                    "-o",
                    SSH_SERVER_ALIVE_COUNT_OPTION,
                    "-o",
                    SSH_CONNECTION_ATTEMPTS_OPTION,
                    "-o",
                    &control_option,
                    alias,
                    "sh",
                    "-lc",
                    &shell_quote(script),
                ]);
                command
            }
        };
        if !interactive {
            command.stdin(Stdio::null());
        }
        command
            .output()
            .with_context(|| format!("failed to execute command on {}", target.id))
    }

    /// Best-effort `uname -s` / `uname -m` for a target's OS/arch, recorded once
    /// in the backup machine registry. Returns None on any failure.
    #[cfg(feature = "controller")]
    pub(crate) fn probe_platform(&self, target: &Target) -> Option<(String, String)> {
        let output = self.run_shell(target, "uname -s; uname -m", false).ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines();
        let os = lines.next()?.trim().to_string();
        let arch = lines.next().unwrap_or("").trim().to_string();
        (!os.is_empty()).then_some((os, arch))
    }

    fn bridge_recently_failed(&self, target_id: &str) -> bool {
        self.bridge_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(target_id)
            .is_some_and(|failed| failed.elapsed() < Duration::from_secs(30))
    }

    fn mark_bridge_failed(&self, target_id: &str) {
        self.bridge_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(target_id.to_string(), Instant::now());
    }

    fn ensure_reverse_tunnel(&self, target: &Target) -> Result<()> {
        let Transport::Ssh { alias } = &target.transport else {
            return Ok(());
        };
        let tunnel = self
            .host_reverse_tunnels
            .get(&target.id)
            .map(String::as_str)
            .unwrap_or(&self.reverse_tunnel)
            .trim();
        if tunnel.is_empty() {
            return Ok(());
        }
        let cache_key = format!("{}\0{tunnel}", target.id);
        if self
            .tunnel_checks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&cache_key)
            .is_some_and(|checked| checked.elapsed() < Duration::from_secs(5))
        {
            return Ok(());
        }
        let _start_guard = TUNNEL_START_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self
            .tunnel_checks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&cache_key)
            .is_some_and(|checked| checked.elapsed() < Duration::from_secs(5))
        {
            return Ok(());
        }
        let control_path = tunnel_control_path(tunnel);
        let check = Command::new("ssh")
            .args(["-S", &control_path, "-O", "check", alias])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if check.is_ok_and(|status| status.success()) {
            self.tunnel_checks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(cache_key, Instant::now());
            return Ok(());
        }
        debug::log(
            "tunnel",
            format!(
                "opening reverse tunnel target={} spec={tunnel} control={control_path}",
                target.id
            ),
        );
        let output = Command::new("ssh")
            .args([
                "-fN",
                "-o",
                "BatchMode=yes",
                "-o",
                &format!("ConnectTimeout={}", self.ssh_connect_timeout_secs),
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "ControlMaster=auto",
                "-o",
                &format!("ControlPath={control_path}"),
                "-R",
                tunnel,
                alias,
            ])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("failed to start reverse tunnel for {}", target.id))?;
        ensure_success(&output, &format!("open reverse tunnel for {}", target.id))?;
        self.tunnel_checks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(cache_key, Instant::now());
        Ok(())
    }
}

pub fn ssh_control_path() -> String {
    format!("/tmp/muxloom-{}-%C", std::process::id())
}

fn tunnel_control_path(tunnel: &str) -> String {
    let digest = Sha256::digest(tunnel.as_bytes());
    let short = hex_digest(&digest[..6]);
    format!("/tmp/muxloom-tunnel-{short}-%C")
}

/// The script a target runs to fetch its own agent runtime. Everything the
/// controller resolved is baked in, so the target only has to reach the
/// release, hash what it got, and move it into place — and it lands in exactly
/// the directories an upload from here would have used.
///
/// The transfer is bounded twice over: eight seconds to connect, and an abort
/// if it drops under 4 KiB/s for twenty. A machine with no route to the
/// release fails in seconds rather than holding the install open until the
/// bridge request times out.
fn remote_pull_script(kind: AgentKind, release: &RemoteRelease, exports: &str) -> String {
    let prelude = format!(
        r#"{exports}
set -e
url={url}
sum={sum}
version={version}
cache="$HOME/.cache/muxloom/install"
mkdir -p "$cache" "$HOME/.local/bin"
payload="$cache/{name}.pull.$$"
rm -f "$payload"
fetch() {{
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --connect-timeout 8 --max-time 900 --speed-limit 4096 --speed-time 20 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q --timeout=20 --tries=1 -O "$2" "$1"
    else
        printf 'this machine has neither curl nor wget\n' >&2
        return 69
    fi
}}
digest() {{
    if command -v {sum_tool} >/dev/null 2>&1; then
        {sum_tool} "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a {bits} "$1" | cut -d' ' -f1
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -{name_of_hash} "$1" | awk '{{print $NF}}'
    else
        printf 'this machine has no {name_of_hash} tool\n' >&2
        return 69
    fi
}}
fetch "$url" "$payload"
actual=$(digest "$payload")
if [ "$actual" != "$sum" ]; then
    rm -f "$payload"
    printf 'checksum mismatch: expected %s, got %s\n' "$sum" "$actual" >&2
    exit 65
fi
"#,
        url = shell_quote(&release.url),
        sum = shell_quote(&release.digest),
        version = shell_quote(&release.version),
        name = kind.as_str(),
        sum_tool = format_args!("{}sum", release.algorithm.as_str()),
        bits = release.algorithm.hex_len() * 4,
        name_of_hash = release.algorithm.as_str(),
    );
    format!("{prelude}{}", remote_install_snippet(kind))
}

/// Put a package that is already on the machine into place. The controller
/// uses this after handing a machine a payload it had no route to fetch for
/// itself; everything past the download is the same either way.
fn remote_unpack_script(kind: AgentKind, payload: &str, version: &str) -> String {
    format!(
        r#"set -e
payload={payload}
version={version}
mkdir -p "$HOME/.local/bin"
{install}"#,
        payload = shell_quote(payload),
        version = shell_quote(version),
        install = remote_install_snippet(kind),
    )
}

/// What a machine does with a verified payload sitting at `$payload`, for the
/// release named by `$version`. Written once so a runtime lands in the same
/// directories whether the machine fetched it or the controller shipped it.
fn remote_install_snippet(kind: AgentKind) -> String {
    match kind {
        // Codex and Pi both ship a directory: the executable alone is not the
        // runtime, so a whole release is unpacked and linked to.
        AgentKind::Codex | AgentKind::Pi => {
            let name = kind.as_str();
            let inner = bundle_executable(kind);
            format!(
                r#"releases="$HOME/.local/share/muxloom/{name}/releases"
stage="$releases/.pull.$$"
rm -rf "$stage"
mkdir -p "$stage"
if ! tar -xzf "$payload" -C "$stage"; then
    rm -rf "$stage" "$payload"
    printf 'could not unpack the {name} package\n' >&2
    exit 65
fi
if [ ! -f "$stage/{inner}" ]; then
    rm -rf "$stage" "$payload"
    printf 'the {name} package did not contain {inner}\n' >&2
    exit 65
fi
chmod 755 "$stage/{inner}"
rm -rf "$releases/$version"
mv "$stage" "$releases/$version"
ln -sfn "$releases/$version/{inner}" "$HOME/.local/bin/{name}"
rm -f "$payload"
"#
            )
        }
        // OpenCode and Agy arrive as tarballs wrapped around one binary.
        AgentKind::OpenCode | AgentKind::Agy => {
            let name = kind.as_str();
            let inner = bundle_executable(kind);
            format!(
                r#"stage="$HOME/.cache/muxloom/install/{name}.unpack.$$"
rm -rf "$stage"
mkdir -p "$stage"
if ! tar -xzf "$payload" -C "$stage"; then
    rm -rf "$stage" "$payload"
    printf 'could not unpack the {name} package\n' >&2
    exit 65
fi
if [ ! -f "$stage/{inner}" ]; then
    rm -rf "$stage" "$payload"
    printf 'the {name} package did not contain {inner}\n' >&2
    exit 65
fi
chmod 755 "$stage/{inner}"
mv -f "$stage/{inner}" "$HOME/.local/bin/{name}"
rm -rf "$stage" "$payload"
"#
            )
        }
        _ => r#"chmod 755 "$payload"
mv -f "$payload" "$HOME/.local/bin/claude"
"#
        .to_string(),
    }
}

/// Where a runtime's own executable sits inside the package its publisher
/// ships. Empty for a runtime that publishes the bare executable.
fn bundle_executable(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Codex => "bin/codex",
        AgentKind::Pi => "pi/pi",
        AgentKind::OpenCode => "package/bin/opencode",
        AgentKind::Agy => "antigravity",
        _ => "",
    }
}

fn controller_download_cache() -> PathBuf {
    crate::config::home_dir_option()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache/muxloom/downloads")
}

#[cfg(feature = "controller")]
fn local_install_home() -> Result<PathBuf> {
    crate::config::home_dir_option()
        .context("HOME is unavailable while installing the local agent runtime")
}

/// Unpack a downloaded package beside its cache entry and hand back the one
/// executable inside it, for the runtimes where that file is the whole runtime
/// and is all a machine needs to be sent.
#[cfg(feature = "controller")]
fn extract_cached_bundle_executable(archive: &Path, kind: AgentKind) -> Result<PathBuf> {
    let inner = bundle_executable(kind);
    if inner.is_empty() {
        bail!("{kind} publishes no package to unpack");
    }
    let parent = archive
        .parent()
        .with_context(|| format!("{kind} package cache path has no parent"))?;
    let extracted = parent.join("extracted");
    let executable = extracted.join(inner);
    if executable.is_file() {
        return Ok(executable);
    }
    let staging = parent.join(format!(".extracted.partial-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let result = (|| -> Result<PathBuf> {
        let file =
            File::open(archive).with_context(|| format!("failed to open {}", archive.display()))?;
        let decoder = flate2::read::GzDecoder::new(file);
        let mut package = tar::Archive::new(decoder);
        package
            .unpack(&staging)
            .with_context(|| format!("failed to unpack {}", archive.display()))?;
        let staged_executable = staging.join(inner);
        if !staged_executable.is_file() {
            bail!("{kind} package did not contain {inner}");
        }
        set_executable(&staged_executable)?;
        if extracted.exists() {
            fs::remove_dir_all(&extracted)?;
        }
        fs::rename(&staging, &extracted)?;
        Ok(executable)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

#[cfg(not(feature = "controller"))]
fn extract_cached_bundle_executable(_archive: &Path, _kind: AgentKind) -> Result<PathBuf> {
    bail!("agent package extraction requires the controller feature")
}

#[cfg(feature = "controller")]
fn install_local_runtime_binary(source: &Path, executable: &str) -> Result<()> {
    install_local_runtime_binary_at(source, executable, &local_install_home()?)
}

#[cfg(not(feature = "controller"))]
fn install_local_runtime_binary(_source: &Path, _executable: &str) -> Result<()> {
    bail!("local agent installation requires the controller feature")
}

#[cfg(feature = "controller")]
fn install_local_runtime_binary_at(source: &Path, executable: &str, home: &Path) -> Result<()> {
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&bin_dir)
        .with_context(|| format!("failed to create {}", bin_dir.display()))?;
    let destination = bin_dir.join(executable);
    let staging = bin_dir.join(format!(".{executable}.partial-{}", std::process::id()));
    let _ = fs::remove_file(&staging);
    fs::copy(source, &staging).with_context(|| {
        format!(
            "failed to stage {} as {}",
            source.display(),
            staging.display()
        )
    })?;
    set_executable(&staging)?;
    fs::rename(&staging, &destination)
        .with_context(|| format!("failed to activate local runtime {}", destination.display()))?;
    Ok(())
}

#[cfg(feature = "controller")]
fn install_local_bundle(archive: &Path, kind: AgentKind, version: &str) -> Result<()> {
    install_local_bundle_at(archive, kind, version, &local_install_home()?)
}

#[cfg(not(feature = "controller"))]
fn install_local_bundle(_archive: &Path, _kind: AgentKind, _version: &str) -> Result<()> {
    bail!("local agent installation requires the controller feature")
}

/// Unpack a runtime that ships as a directory into a release of its own and
/// point this machine's `~/.local/bin` at it. Keeping each version whole is
/// what lets the executable find the files its publisher put beside it.
#[cfg(all(feature = "controller", unix))]
fn install_local_bundle_at(
    archive: &Path,
    kind: AgentKind,
    version: &str,
    home: &Path,
) -> Result<()> {
    let name = kind.as_str();
    let inner = bundle_executable(kind);
    if inner.is_empty() {
        bail!("{kind} publishes no package to unpack");
    }
    let releases = home.join(format!(".local/share/muxloom/{name}/releases"));
    let release = releases.join(version);
    let staging = releases.join(format!(".{version}.partial-{}", std::process::id()));
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&releases)?;
    fs::create_dir_all(&bin_dir)?;
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;

    let result = (|| -> Result<()> {
        let file =
            File::open(archive).with_context(|| format!("failed to open {}", archive.display()))?;
        let decoder = flate2::read::GzDecoder::new(file);
        let mut package = tar::Archive::new(decoder);
        package
            .unpack(&staging)
            .with_context(|| format!("failed to unpack {}", archive.display()))?;
        let executable = staging.join(inner);
        if !executable.is_file() {
            bail!("{kind} package did not contain {inner}");
        }
        set_executable(&executable)?;
        if release.exists() {
            fs::remove_dir_all(&release).with_context(|| {
                format!(
                    "failed to replace local {kind} release {}",
                    release.display()
                )
            })?;
        }
        fs::rename(&staging, &release).with_context(|| {
            format!(
                "failed to activate local {kind} release {}",
                release.display()
            )
        })?;
        activate_local_runtime_link(&release.join(inner), &bin_dir.join(name))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

#[cfg(all(feature = "controller", not(unix)))]
fn install_local_bundle_at(
    _archive: &Path,
    _kind: AgentKind,
    _version: &str,
    _home: &Path,
) -> Result<()> {
    bail!("local agent package installation is unsupported on this platform")
}

#[cfg(all(feature = "controller", unix))]
fn activate_local_runtime_link(source: &Path, destination: &Path) -> Result<()> {
    use std::os::unix::fs::symlink;

    let staging = destination.with_extension(format!("partial-{}", std::process::id()));
    let _ = fs::remove_file(&staging);
    symlink(source, &staging).with_context(|| {
        format!(
            "failed to stage local runtime link from {}",
            source.display()
        )
    })?;
    fs::rename(&staging, destination)
        .with_context(|| format!("failed to activate {}", destination.display()))?;
    Ok(())
}

#[cfg(feature = "controller")]
fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)?;
    }
    let _ = path;
    Ok(())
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
        bail!("agent downloads require the controller feature")
    }
}

fn parse_reverse_tunnel(value: &str) -> Option<(u16, &str, u16)> {
    let mut fields = value.trim().split(':');
    let remote_port = fields.next()?.parse().ok()?;
    let local_host = fields.next()?;
    let local_port = fields.next()?.parse().ok()?;
    (fields.next().is_none() && remote_port > 0 && local_port > 0 && !local_host.is_empty())
        .then_some((remote_port, local_host, local_port))
}

fn validate_release_name(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        bail!("release server returned an invalid version name");
    }
    Ok(value.to_string())
}

fn validate_digest(value: &str, algorithm: DigestAlgorithm) -> Result<()> {
    if value.len() == algorithm.hex_len() && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        bail!(
            "release manifest returned an invalid {} digest",
            algorithm.as_str()
        )
    }
}

fn checksum_for_asset(manifest: &str, asset: &str) -> Option<String> {
    manifest.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let checksum = fields.next()?;
        let filename = fields.next()?.trim_start_matches('*');
        (filename == asset && validate_digest(checksum, DigestAlgorithm::Sha256).is_ok())
            .then(|| checksum.to_ascii_lowercase())
    })
}

/// What a registry package manifest says to download, and what it must hash
/// to. A manifest says *what* to fetch, not *where from*: only the registry
/// the manifest was itself read from may serve the payload, so a tarball URL
/// pointing anywhere else is refused rather than followed.
fn registry_distribution(manifest: &Value) -> Result<(String, String, DigestAlgorithm)> {
    let distribution = manifest
        .get("dist")
        .context("the package manifest carries no distribution")?;
    let url = distribution
        .get("tarball")
        .and_then(Value::as_str)
        .context("the package manifest names no tarball")?;
    if !url.starts_with(&format!("{NPM_REGISTRY}/")) {
        bail!("the package manifest points somewhere other than the registry");
    }
    let integrity = distribution
        .get("integrity")
        .and_then(Value::as_str)
        .context("the package manifest carries no integrity digest")?;
    let (digest, algorithm) = digest_from_integrity(integrity)?;
    Ok((url.to_string(), digest, algorithm))
}

/// What the Antigravity CLI release manifest says to download and verify.
/// Only Google's official Antigravity release bucket prefix is accepted so a
/// manifest cannot redirect the download onto an arbitrary host.
fn agy_release_manifest(manifest: &Value) -> Result<(String, String, String)> {
    let version = validate_release_name(
        manifest
            .get("version")
            .and_then(Value::as_str)
            .context("Agy release manifest names no version")?,
    )?;
    let url = manifest
        .get("url")
        .and_then(Value::as_str)
        .context("Agy release manifest names no payload URL")?;
    if !url.starts_with(AGY_PAYLOAD_PREFIX) {
        bail!("Agy release manifest points outside the official release host");
    }
    let digest = manifest
        .get("sha512")
        .and_then(Value::as_str)
        .context("Agy release manifest carries no sha512 digest")?;
    validate_digest(digest, DigestAlgorithm::Sha512)?;
    Ok((version, url.to_string(), digest.to_ascii_lowercase()))
}

/// Turn an npm `integrity` string into the plain hex digest the rest of the
/// install path speaks. The registry writes it as `<algorithm>-<base64>`,
/// which is the same number in another alphabet — and it, not us, picks which
/// algorithm that is, so the caller has to be told.
fn digest_from_integrity(integrity: &str) -> Result<(String, DigestAlgorithm)> {
    let (name, encoded) = integrity
        .trim()
        .split_once('-')
        .context("package manifest carries no integrity digest")?;
    let algorithm = match name {
        "sha512" => DigestAlgorithm::Sha512,
        "sha256" => DigestAlgorithm::Sha256,
        other => bail!("package manifest uses an unsupported {other} integrity digest"),
    };
    let digest = hex_digest(&base64_decode(encoded)?);
    validate_digest(&digest, algorithm)?;
    Ok((digest, algorithm))
}

/// Standard base64, padded, no line breaks — the shape npm writes integrity
/// digests in. Anything else is a manifest we should not be trusting.
fn base64_decode(value: &str) -> Result<Vec<u8>> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let value = value.trim().as_bytes();
    if value.is_empty() || value.len() % 4 != 0 {
        bail!("package manifest carries a malformed base64 digest");
    }
    let body = value.strip_suffix(b"==").unwrap_or(value);
    let body = body.strip_suffix(b"=").unwrap_or(body);
    let padding = value.len() - body.len();
    if padding > 2 || body.len() % 4 == 1 {
        bail!("package manifest carries a malformed base64 digest");
    }

    let mut output = Vec::with_capacity(body.len() / 4 * 3);
    let mut accumulator: u32 = 0;
    let mut bits = 0u32;
    for byte in body {
        let index = ALPHABET
            .iter()
            .position(|candidate| candidate == byte)
            .context("package manifest carries a malformed base64 digest")?;
        accumulator = (accumulator << 6) | index as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((accumulator >> bits) as u8);
        }
    }
    Ok(output)
}

fn digest_file(path: &Path, algorithm: DigestAlgorithm) -> Result<String> {
    let mut file = fs::File::open(path)
        .with_context(|| format!("failed to open {} for checksum", path.display()))?;
    let mut sha256 = Sha256::new();
    let mut sha512 = Sha512::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("failed to read {} for checksum", path.display()))?;
        if read == 0 {
            break;
        }
        match algorithm {
            DigestAlgorithm::Sha256 => sha256.update(&buffer[..read]),
            DigestAlgorithm::Sha512 => sha512.update(&buffer[..read]),
        }
    }
    Ok(match algorithm {
        DigestAlgorithm::Sha256 => hex_digest(&sha256.finalize()),
        DigestAlgorithm::Sha512 => hex_digest(&sha512.finalize()),
    })
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn parse_history_page(output: &str, offset_from_bottom: usize) -> Result<HistoryPage> {
    let mut lines = output.splitn(2, '\n');
    let info = lines.next().unwrap_or_default();
    let Some(info) = info.strip_prefix("__AD_INFO__") else {
        bail!("tmux returned malformed history metadata");
    };
    let fields: Vec<_> = info.split('\t').collect();
    if fields.len() < 3 {
        bail!("tmux returned incomplete history metadata");
    }
    Ok(HistoryPage {
        text: lines.next().unwrap_or_default().trim_end().to_string(),
        history_size: fields[0].parse().unwrap_or(0),
        pane_height: fields[1].parse().unwrap_or(0),
        pane_width: fields[2].parse().unwrap_or(0),
        offset_from_bottom: fields
            .get(3)
            .and_then(|value| value.parse().ok())
            .unwrap_or(offset_from_bottom),
        // tmux keeps its scrollback as rendered rows and captures it that way,
        // so a pane it hands back is already in the unit rows are counted in.
        rendered: true,
        // `#{history_size}` measures the whole pane, so it already says where
        // the history ends.
        more_history: false,
    })
}

/// The question a dialog is asking, in the words it is asking it.
///
/// This names what a session is waiting on; it never decides whether it is
/// waiting. That is read off the terminal's state (see [`crate::activity`]),
/// and the words are only looked for once it says so.
///
/// A dialog draws its question above its answers, so the question is the last
/// row of prose above the block of numbered options at the bottom of the
/// screen. Box borders and transcript markers are stripped, and a row that
/// says nothing a person could read as a question — chrome, a bare rule, a
/// row of buttons — is skipped rather than reported. Only the bottom of what
/// was drawn is read: a numbered list higher up is transcript.
///
/// `None` when the dialog draws no numbered options, or nothing above them
/// reads as a question.
pub(crate) fn dialog_question(screen: &str) -> Option<String> {
    let mut rows: Vec<&str> = screen.lines().collect();
    while rows.last().is_some_and(|row| row.trim().is_empty()) {
        rows.pop();
    }
    let tail = &rows[rows.len().saturating_sub(DIALOG_TAIL_LINES)..];
    question_line(tail)
}

/// How far up from the bottom of what was drawn a dialog is looked for. A
/// full-height pane draws its dialog well above the empty bottom of the grid,
/// so this counts from the last drawn row.
const DIALOG_TAIL_LINES: usize = 24;

fn question_line(rows: &[&str]) -> Option<String> {
    // A dialog marks the option the keyboard is on (`❯ 1. Yes`, `› 1. Yes`); a
    // numbered list in an answer marks none, and an idle agent whose last
    // answer ended in one read as waiting on the sentence above it. So the
    // marked option is what the dialog is found by, not the last numbered row:
    // a dialog can end in an option of its own below a rule ("4. Chat about
    // this"), and reading up from that one took an option's description for
    // the question.
    let marked = rows.iter().rposition(|line| selector_line(line))?;
    let depth = option_depth(rows[marked]);
    // Up past the other options, the rows that carry an option's description
    // on, and the blank rows between them: the question is the first row of
    // prose above all of them.
    rows[..marked]
        .iter()
        .rev()
        .filter(|line| {
            !(line.trim().is_empty() || numbered_option_line(line) || indent(line) >= depth)
        })
        .find_map(|line| dialog_prose(line))
}

/// Whether the bottom of what was drawn is a dialog: a block of numbered
/// options with one of them marked, whether or not a question can be read
/// above it.
pub(crate) fn dialog_shown(screen: &str) -> bool {
    let mut rows: Vec<&str> = screen.lines().collect();
    while rows.last().is_some_and(|row| row.trim().is_empty()) {
        rows.pop();
    }
    rows[rows.len().saturating_sub(DIALOG_TAIL_LINES)..]
        .iter()
        .any(|line| selector_line(line))
}

/// The column an option's number starts at: what its description is indented
/// past, and what the question is not.
fn option_depth(line: &str) -> usize {
    line.chars()
        .position(|glyph| glyph.is_ascii_digit())
        .unwrap_or(0)
}

fn indent(line: &str) -> usize {
    line.chars()
        .take_while(|glyph| glyph.is_whitespace())
        .count()
}

/// One row of a dialog with its chrome taken off, if what is left reads as
/// something a person was asked.
fn dialog_prose(line: &str) -> Option<String> {
    let stripped = line
        .trim()
        .trim_start_matches([
            '│', '┃', '┆', '┇', '╭', '╮', '╯', '╰', '┌', '┐', '└', '┘', '╹', '╺', '─', '━', '⏺',
            '⎿', '✻', '✽', '✶', '✳', '✢', '❯', '›', '»', '▸', '·', '*', '•',
        ])
        .trim_end_matches(['│', '┃', '┆', '┇', '╮', '╯', '─', '━'])
        .trim();
    // Long enough to be a sentence, short enough to be a question rather than
    // the paragraph of transcript a dialog was drawn over.
    if stripped.chars().count() < 8 || stripped.chars().count() > 200 {
        return None;
    }
    if !stripped.chars().any(char::is_alphanumeric) {
        return None;
    }
    // An option row is the dialog's answers restated, not its question.
    if numbered_option_line(stripped) || selector_line(stripped) {
        return None;
    }
    Some(match stripped.chars().count() > 80 {
        true => format!("{}…", stripped.chars().take(79).collect::<String>()),
        false => stripped.to_string(),
    })
}

/// A numbered option row, with or without the selection cursor.
fn numbered_option_line(line: &str) -> bool {
    let value = line
        .trim_start()
        .trim_start_matches(['❯', '›'])
        .trim_start();
    let digits = value.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && matches!(value.chars().nth(digits), Some('.') | Some(')') | Some(':'))
}

/// A line like `❯ 2. Fix the test` — a selection cursor on a numbered option.
fn selector_line(line: &str) -> bool {
    let value = line.trim_start();
    let Some(rest) = value.strip_prefix('❯').or_else(|| value.strip_prefix('›')) else {
        return false;
    };
    let rest = rest.trim_start();
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && matches!(rest.chars().nth(digits), Some('.') | Some(')') | Some(':'))
}

/// How far up from the bottom of a screen a prompt box is looked for. Both
/// CLIs draw theirs against the footer; anything higher is transcript.
const COMPOSER_TAIL_LINES: usize = 16;
/// Rows Claude Code draws below its prompt box — a hint line, sometimes two.
const CLAUDE_FOOTER_LINES: usize = 3;
/// Rows its box may hold before what is between two rules stops being a prompt
/// and starts being transcript that happens to sit between two separators.
const CLAUDE_BOX_LINES: usize = 10;
/// The shortest run of box-drawing horizontal that reads as a rule rather than
/// as prose that happens to contain one.
const RULE_MIN_LEN: usize = 20;

/// The placeholders Codex greys into an empty composer. Text there is not text
/// anybody typed.
const CODEX_PLACEHOLDERS: [&str; 3] = [
    "Ask Codex to do anything",
    "Send a message",
    "Type a message",
];

/// The glyph each CLI paints at the head of its live prompt line. A transcript
/// row can carry the same glyph too, but it scrolls above the composer region,
/// so a bottom-row match amid a screen's frame is taken as the live input line.
/// The set is shared across the two CLIs because both cycle the same cursor
/// glyphs; a wrong guess only costs a delivery being held instead of rushed.
const PROMPT_GLYPHS: [char; 4] = ['❯', '›', '>', '»'];

/// The empty-state strings pi greys into its composer, text that is not text
/// anybody typed.
#[cfg_attr(not(unix), allow(dead_code))]
const PI_PLACEHOLDERS: [&str; 3] = ["Ask anything", "Type a message", "Send a message"];

/// The empty-state strings OpenCode shows while its (multi-line) composer is
/// empty.
#[cfg_attr(not(unix), allow(dead_code))]
const OPENCODE_PLACEHOLDERS: [&str; 3] = ["Send a message", "Ask anything", "Type a message"];

/// The empty-state strings Antigravity CLI (`agy`) shows in its composer box.
#[cfg_attr(not(unix), allow(dead_code))]
const AGY_PLACEHOLDERS: [&str; 7] = [
    "Ask anything",
    "Send a message",
    "Type a message",
    "Auto mode:",
    "Accept-edits mode:",
    "Plan mode:",
    "Press shift+tab to cycle",
];

#[cfg_attr(not(unix), allow(dead_code))]
fn is_agy_placeholder(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.is_empty()
        || AGY_PLACEHOLDERS
            .iter()
            .any(|placeholder| trimmed.starts_with(placeholder))
        || trimmed.ends_with("(shift+tab to cycle)")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyFooter {
    Working,
    Idle,
    Other,
}

fn non_empty_tail_rows(screen: &str) -> Vec<&str> {
    let mut rows: Vec<&str> = screen.lines().collect();
    while rows.last().is_some_and(|row| row.trim().is_empty()) {
        rows.pop();
    }
    rows
}

fn is_agy_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if is_rule(trimmed) {
        return true;
    }
    let leading = trimmed.chars().take_while(|c| *c == '─').count();
    leading >= RULE_MIN_LEN && trimmed.ends_with('─')
}

fn agy_is_task_strip(top_rule: &str, band: &[&str], footer: &[&str]) -> bool {
    if band.is_empty() || band.len() > 8 {
        return false;
    }
    top_rule.contains("ctx ")
        || footer
            .iter()
            .any(|line| line.contains("task(s)") || line.contains("/tasks"))
        || band.iter().any(|line| {
            let trimmed = line.trim_end();
            line.contains("● [")
                || trimmed.ends_with(" running")
                || trimmed.ends_with(" done")
                || trimmed.ends_with(" failed")
        })
}

/// Locate the `(top_rule, bottom_rule)` row indices of `agy`'s composer box
/// inside `tail`, skipping an optional background-task strip drawn between the
/// composer's `ctx XX%` bottom rule and a third rule above the footer.
fn agy_composer_bounds(tail: &[&str]) -> Option<(usize, usize)> {
    let rules: Vec<usize> = tail
        .iter()
        .enumerate()
        .filter_map(|(index, line)| is_agy_rule(line).then_some(index))
        .collect();
    let &r_last = rules.last()?;
    if tail.len() - r_last - 1 > CLAUDE_FOOTER_LINES {
        return None;
    }
    let footer = &tail[r_last + 1..];
    if rules.len() >= 3 {
        let r_prev = rules[rules.len() - 2];
        let r_top = rules[rules.len() - 3];
        let band = &tail[r_prev + 1..r_last];
        if agy_is_task_strip(tail[r_prev], band, footer) {
            let box_len = r_prev.saturating_sub(r_top + 1);
            if box_len > 0 && box_len <= CLAUDE_BOX_LINES {
                return Some((r_top, r_prev));
            }
        }
    }
    if rules.len() >= 2 {
        let r_top = rules[rules.len() - 2];
        let box_len = r_last.saturating_sub(r_top + 1);
        if box_len > 0 && box_len <= CLAUDE_BOX_LINES {
            return Some((r_top, r_last));
        }
    }
    None
}

/// Whether `agy` is showing its normal composer box with either the idle
/// (`? for shortcuts`) or active-turn (`esc to cancel`) footer below it.
/// Modal permission and `ask_question` dialogs replace the composer box and
/// footer, so an active composer guarantees anything above its top rule is
/// transcript rather than an open dialog.
fn agy_has_active_composer(rows: &[&str]) -> bool {
    let footer_tail = &rows[rows.len().saturating_sub(4)..];
    let has_known_footer = footer_tail.iter().any(|line| {
        let lower = line.trim_start().to_ascii_lowercase();
        lower.starts_with("? for shortcuts") || lower.starts_with("esc to cancel")
    });
    if !has_known_footer {
        return false;
    }
    let tail = &rows[rows.len().saturating_sub(COMPOSER_TAIL_LINES)..];
    agy_composer_bounds(tail).is_some()
}

fn is_braille_spinner_line(line: &str) -> bool {
    let mut chars = line.trim_start().chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !matches!(first, '\u{2800}'..='\u{28ff}') {
        return false;
    }
    let rest = chars.as_str();
    rest.starts_with(char::is_whitespace) && !rest.trim().is_empty()
}

fn agy_footer_state(screen: &str) -> AgyFooter {
    let rows = non_empty_tail_rows(screen);
    if rows.is_empty() {
        return AgyFooter::Other;
    }
    let footer_tail = &rows[rows.len().saturating_sub(4)..];
    if footer_tail.iter().any(|line| {
        line.trim_start()
            .to_ascii_lowercase()
            .starts_with("esc to cancel")
    }) {
        return AgyFooter::Working;
    }
    if footer_tail.iter().any(|line| {
        line.trim_start()
            .to_ascii_lowercase()
            .starts_with("? for shortcuts")
    }) {
        return AgyFooter::Idle;
    }
    let recent = &rows[rows.len().saturating_sub(8)..];
    if recent.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("(esc to cancel)") || lower.contains("(enter/esc to cancel)")
    }) {
        return AgyFooter::Working;
    }
    let composer_tail = &rows[rows.len().saturating_sub(COMPOSER_TAIL_LINES)..];
    if let Some((top, _)) = agy_composer_bounds(composer_tail) {
        let above_start = top.saturating_sub(2);
        if composer_tail[above_start..top]
            .iter()
            .any(|line| is_braille_spinner_line(line))
        {
            return AgyFooter::Working;
        }
    }
    AgyFooter::Other
}

fn agy_numbered_selector_line(line: &str) -> bool {
    let value = line.trim_start();
    let Some(rest) = value
        .strip_prefix('>')
        .or_else(|| value.strip_prefix('▸'))
        .or_else(|| value.strip_prefix('▶'))
        .or_else(|| value.strip_prefix('❯'))
        .or_else(|| value.strip_prefix('›'))
    else {
        return false;
    };
    let rest = rest.trim_start();
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && matches!(rest.chars().nth(digits), Some('.') | Some(')') | Some(':'))
}

fn agy_numbered_option_line(line: &str) -> bool {
    let value = line
        .trim_start()
        .trim_start_matches(['❯', '›', '>', '▸', '▶'])
        .trim_start();
    let digits = value.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && matches!(value.chars().nth(digits), Some('.') | Some(')') | Some(':'))
}

fn agy_checkbox_selector_line(line: &str) -> bool {
    let value = line.trim_start();
    let Some(rest) = value
        .strip_prefix('>')
        .or_else(|| value.strip_prefix('❯'))
        .or_else(|| value.strip_prefix('›'))
        .or_else(|| value.strip_prefix('▸'))
        .or_else(|| value.strip_prefix('▶'))
    else {
        return false;
    };
    let rest = rest.trim_start();
    rest.starts_with("[ ]") || rest.starts_with("[x]") || rest.starts_with("[X]")
}

fn agy_checkbox_option_line(line: &str) -> bool {
    let value = line
        .trim_start()
        .trim_start_matches(['❯', '›', '>', '▸', '▶'])
        .trim_start();
    value.starts_with("[ ]") || value.starts_with("[x]") || value.starts_with("[X]")
}

fn agy_numbered_option_number(line: &str) -> Option<u32> {
    let value = line
        .trim_start()
        .trim_start_matches(['❯', '›', '>', '▸', '▶'])
        .trim_start();
    let digits = value.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && matches!(value.chars().nth(digits), Some('.') | Some(')') | Some(':')) {
        value[..digits].parse().ok()
    } else {
        None
    }
}

fn agy_explicit_prompt_line(line: &str) -> bool {
    let trimmed = line.trim();
    const HEADERS: [&str; 6] = [
        "Grant requested permission?",
        "Run this command?",
        "Allow access to this file?",
        "Do you want to proceed?",
        "Confirm banked quota reset?",
        "Discard changes?",
    ];
    HEADERS.iter().any(|header| trimmed.contains(header))
        || trimmed.ends_with("? [y/N]:")
        || trimmed.ends_with("? [y/N]")
        || trimmed.ends_with("? [Y/n]:")
        || trimmed.ends_with("? [Y/n]")
}

fn agy_permission_option_line(line: &str) -> bool {
    let trimmed = line.trim();
    const OPTIONS: [&str; 9] = [
        "Yes, run command",
        "Yes, allow access",
        "Yes, allow tool call",
        "Yes, accept this change",
        "Yes, allow creation",
        "Yes, and always allow",
        "No, deny permission",
        "No, deny access",
        "No, deny creation",
    ];
    OPTIONS.iter().any(|option| trimmed.contains(option))
}

fn agy_dialog_question(screen: &str) -> (bool, Option<String>) {
    let rows = non_empty_tail_rows(screen);
    if rows.is_empty() || agy_has_active_composer(&rows) {
        return (false, None);
    }
    let tail = &rows[rows.len().saturating_sub(DIALOG_TAIL_LINES)..];

    // 1. Standard `❯ 1.` / `› 1.` selector dialog.
    if let Some(question) = question_line(tail) {
        return (true, Some(question));
    }
    if tail.iter().any(|line| selector_line(line)) {
        return (true, None);
    }

    // 2. Agy numbered option block (`> 1. ...` / `▸ 1. ...`) with at least one
    //    sibling numbered option so a single user prompt like `> 1. fix bug` in
    //    the composer is never misread as a dialog.
    if let Some(marked) = tail
        .iter()
        .rposition(|line| agy_numbered_selector_line(line))
    {
        let option_count = tail
            .iter()
            .filter(|line| agy_numbered_option_line(line))
            .count();
        if option_count >= 2 {
            // Prefer an explicit prompt header above the selected option so
            // wrapped column-0 lines inside long options never mask the prompt.
            if let Some(header) = tail[..marked]
                .iter()
                .rev()
                .find(|line| agy_explicit_prompt_line(line))
                && let Some(prose) = dialog_prose(header)
            {
                return (true, Some(prose));
            }
            // Otherwise walk above option `1.` of this block so wrapped option
            // lines between `1.` and `marked` are skipped cleanly.
            let block_start = tail[..=marked]
                .iter()
                .rposition(|line| agy_numbered_option_number(line) == Some(1))
                .unwrap_or(marked);
            let depth = option_depth(tail[block_start]);
            let question = tail[..block_start]
                .iter()
                .rev()
                .filter(|line| {
                    !(line.trim().is_empty()
                        || agy_numbered_option_line(line)
                        || indent(line) >= depth)
                })
                .find_map(|line| dialog_prose(line));
            return (true, question);
        }
    }

    // 3. Agy checkbox multi-select dialog (`> [ ] ...` with >= 2 checkbox options).
    if let Some(marked) = tail
        .iter()
        .rposition(|line| agy_checkbox_selector_line(line))
    {
        let option_count = tail
            .iter()
            .filter(|line| agy_checkbox_option_line(line))
            .count();
        if option_count >= 2 {
            let question = tail[..marked]
                .iter()
                .rev()
                .filter(|line| !(line.trim().is_empty() || agy_checkbox_option_line(line)))
                .find_map(|line| dialog_prose(line));
            return (true, question);
        }
    }

    // 4. Explicit Agy permission / confirmation prompts near the bottom.
    let recent = &tail[tail.len().saturating_sub(12)..];
    if let Some(header) = recent
        .iter()
        .rev()
        .find(|line| agy_explicit_prompt_line(line))
    {
        return (true, dialog_prose(header));
    }
    if let Some(opt_idx) = recent
        .iter()
        .rposition(|line| agy_permission_option_line(line))
    {
        let question = recent[..opt_idx]
            .iter()
            .rev()
            .filter(|line| !(line.trim().is_empty() || agy_permission_option_line(line)))
            .find_map(|line| dialog_prose(line))
            .or_else(|| Some("Permission requested".to_string()));
        return (true, question);
    }

    (false, None)
}

fn is_agy_completion_notice(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.contains("is ready for input")
        || lower.contains("ready for input")
        || lower.contains("turn finished")
}

fn strip_agy_banner_frame(line: &str) -> &str {
    const BORDERS: &[char] = &[
        '│', '┃', '▎', '▍', '▌', '╭', '╮', '╰', '╯', '┌', '┐', '└', '┘', '─', '━',
    ];
    const ICONS: &[char] = &['✕', '✗', '✘', '⚠', '!', '•', '●', '◦', '*'];
    let trimmed = line.trim().trim_matches(BORDERS).trim();
    trimmed.trim_start_matches(ICONS).trim()
}

fn line_has_agy_manual_cancel(lower: &str) -> bool {
    const PHRASES: [&str; 9] = [
        "canceled by user",
        "cancelled by user",
        "step was canceled",
        "step was cancelled",
        "turn canceled",
        "turn cancelled",
        "interrupted by user",
        "was interrupted by the stop",
        "request aborted by user",
    ];
    if PHRASES.iter().any(|phrase| lower.contains(phrase)) {
        return true;
    }
    matches!(
        lower,
        "interrupted" | "interrupted." | "canceled" | "canceled." | "cancelled" | "cancelled."
    )
}

fn looks_like_code_or_grep_line(raw: &str) -> bool {
    let trimmed = raw.trim_start();
    if trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("diff --git ")
        || trimmed.starts_with("@@ ")
        || trimmed.starts_with("$ ")
        || (trimmed.starts_with('+') && !trimmed.starts_with("+++"))
        || (trimmed.starts_with('-') && !trimmed.starts_with("--- ") && !trimmed.starts_with("- "))
    {
        return true;
    }
    // `123: ...` or `src/file.rs:123:...` from grep/ripgrep/compiler output.
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && matches!(trimmed.chars().nth(digits), Some(':') | Some('│')) {
        return true;
    }
    if let Some((left, right)) = trimmed.split_once(':')
        && !left.contains(' ')
        && (left.contains('/')
            || left.ends_with(".rs")
            || left.ends_with(".js")
            || left.ends_with(".ts")
            || left.ends_with(".py")
            || left.ends_with(".go"))
        && right.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return true;
    }
    const CODE_TOKENS: [&str; 8] = [
        "fn ",
        "let ",
        "const ",
        "pub ",
        "assert!",
        "assert_eq!",
        "\");",
        "\",",
    ];
    CODE_TOKENS.iter().any(|token| trimmed.contains(token))
}

fn line_has_agy_quota_drain(lower: &str) -> bool {
    const PHRASES: [&str; 13] = [
        "exhausted your quota",
        "model quota exhausted",
        "quota exhausted",
        "reached your quota limit",
        "quota limit reached",
        "usage limit reached",
        "third-party quota reached",
        "exceeded your current quota",
        "quota has been exceeded",
        "quota for this account is used up",
        "ran out of quota",
        "ai: out of credits",
        "out of credits",
    ];
    if PHRASES.iter().any(|phrase| lower.contains(phrase)) {
        return true;
    }
    let mentions_window = lower.contains("weekly limit")
        || lower.contains("5-hour limit")
        || lower.contains("five-hour limit")
        || lower.contains("5h limit")
        || lower.contains("hour usage limit");
    mentions_window
        && (lower.contains("reached") || lower.contains("exhausted") || lower.contains("exceeded"))
}

/// Detect whether a stopped/idle Agy screen ended automatically because the
/// account's model or usage quota drained (never because the user canceled or
/// paused on an ordinary tool permission prompt).
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn agy_screen_shows_quota_drain(screen: &str, live_notice: Option<&str>) -> bool {
    if agy_footer_state(screen) == AgyFooter::Working {
        return false;
    }
    let rows = non_empty_tail_rows(screen);
    if rows.is_empty() {
        return live_notice.is_some_and(|notice| {
            let clean = strip_agy_banner_frame(notice).to_ascii_lowercase();
            !line_has_agy_manual_cancel(&clean) && line_has_agy_quota_drain(&clean)
        });
    }

    let composer_tail = &rows[rows.len().saturating_sub(COMPOSER_TAIL_LINES)..];
    let inspect_slice: &[&str] = if let Some((top, _)) = agy_composer_bounds(composer_tail) {
        let composer_top_in_rows = rows.len() - composer_tail.len() + top;
        let above = &rows[..composer_top_in_rows];
        &above[above.len().saturating_sub(14)..]
    } else {
        let bottom = &rows[rows.len().saturating_sub(16)..];
        if bottom
            .iter()
            .any(|line| agy_explicit_prompt_line(line) || agy_permission_option_line(line))
        {
            return false;
        }
        bottom
    };

    if let Some(notice) = live_notice {
        let clean = strip_agy_banner_frame(notice).to_ascii_lowercase();
        if line_has_agy_manual_cancel(&clean) {
            return false;
        }
    }
    for line in inspect_slice {
        let clean = strip_agy_banner_frame(line).to_ascii_lowercase();
        if line_has_agy_manual_cancel(&clean) {
            return false;
        }
    }

    if let Some(notice) = live_notice {
        let clean = strip_agy_banner_frame(notice).to_ascii_lowercase();
        if line_has_agy_quota_drain(&clean) {
            return true;
        }
    }
    inspect_slice.iter().any(|line| {
        if looks_like_code_or_grep_line(line) {
            return false;
        }
        let clean = strip_agy_banner_frame(line).to_ascii_lowercase();
        !clean.is_empty() && line_has_agy_quota_drain(&clean)
    })
}

/// Unified agent status classifier shared by the daemon snapshot and the live
/// attached terminal in the dashboard so both always agree.
///
/// `last_input` is `Some(epoch_ms)` on the daemon (compared against
/// `notice.at`) or `None` on the dashboard (which reads `activity.asked`).
pub(crate) fn classify_agent_status(
    kind: AgentKind,
    activity: &Activity,
    screen: &str,
    last_input: Option<u64>,
) -> (Status, Option<String>) {
    let live_notice = activity.notice.as_ref().filter(|notice| match last_input {
        Some(input_at) => notice.at > input_at,
        None => activity.asked,
    });

    if kind == AgentKind::Agy {
        let (has_dialog, dialog_q) = agy_dialog_question(screen);
        let attention_notice =
            live_notice.filter(|notice| notice.at != 0 && !is_agy_completion_notice(&notice.text));
        if has_dialog || attention_notice.is_some() {
            let reason = attention_notice
                .map(|notice| notice.text.clone())
                .or(dialog_q)
                .unwrap_or_else(|| WAITING_FOR_INPUT.to_string());
            return (Status::Waiting, Some(reason));
        }
        return match agy_footer_state(screen) {
            AgyFooter::Working => {
                if activity.quiet_ms < SPINNER_HELD_QUIET_MS {
                    (Status::Working, None)
                } else {
                    (Status::Idle, None)
                }
            }
            AgyFooter::Idle => (Status::Idle, None),
            AgyFooter::Other => {
                let status = agent_status_on_screen(activity, false, false);
                let reason = (status == Status::Waiting).then(|| WAITING_FOR_INPUT.to_string());
                (status, reason)
            }
        };
    }

    let dialog = dialog_question(screen);
    let status = agent_status_on_screen(
        activity,
        dialog.is_some() || dialog_shown(screen),
        kind == AgentKind::Claude,
    );
    let reason = (status == Status::Waiting).then(|| {
        live_notice
            .map(|notice| notice.text.clone())
            .or(dialog)
            .unwrap_or_else(|| WAITING_FOR_INPUT.to_string())
    });
    (status, reason)
}

/// Read a session's prompt box off its screen.
///
/// [`Composer::Absent`] means the box was looked for and is not there — a
/// dialog is up, the CLI is still starting, something else has the pty. `None`
/// means there is no box to read at all, which is only ever a plain terminal;
/// every managed agent — Codex, Claude, and now pi and OpenCode — has one, and
/// callers treat `None` as "no reason to hold anything back" the way they did
/// before pi and OpenCode were learned.
///
/// Only the daemon reads a prompt box, and there is no daemon off Unix, so
/// this and everything under it are unreachable there. Allowed rather than
/// `cfg`'d out: it is plain text work, and the tests for it are worth running
/// wherever they can run.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn composer(kind: AgentKind, screen: &str) -> Option<Composer> {
    let mut lines: Vec<&str> = screen.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let tail = &lines[lines.len().saturating_sub(COMPOSER_TAIL_LINES)..];
    match kind {
        AgentKind::Claude => Some(claude_composer(tail)),
        AgentKind::Codex => Some(codex_composer(tail)),
        AgentKind::Pi => Some(pi_composer(tail)),
        AgentKind::OpenCode => Some(opencode_composer(tail)),
        AgentKind::Agy => Some(agy_composer(tail)),
        AgentKind::Terminal => None,
    }
}

/// The unsent text currently sitting in a session's composer box, read the
/// same way [`composer`] reads its state.
///
/// The outbox drainer compares successive reads to tell a draft that is still
/// being typed from one that has been abandoned, and ages a queued message
/// off that. Only the box is read, never the whole screen: a working turn
/// repaints the spinner and status line every second, so a whole-screen
/// comparison would read "still typing" forever.
///
/// `None` — no box is drawn (an [`Composer::Absent`] case: a dialog, a launch,
/// a process that is no longer the agent) or the box is empty with no
/// placeholder, so there is nothing to wait on or age. `Some("")` — the box is
/// drawn and ready. `Some(draft)` — the unsent draft, which is what changes as
/// somebody types.
#[cfg(unix)]
pub(crate) fn composer_text(kind: AgentKind, screen: &str) -> Option<String> {
    let mut lines: Vec<&str> = screen.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let tail = &lines[lines.len().saturating_sub(COMPOSER_TAIL_LINES)..];
    match kind {
        AgentKind::Claude => claude_composer_text(tail),
        AgentKind::Codex => codex_composer_text(tail),
        AgentKind::Pi => pi_composer_text(tail),
        AgentKind::OpenCode => opencode_composer_text(tail),
        AgentKind::Agy => agy_composer_text(tail),
        AgentKind::Terminal => None,
    }
}

#[cfg(unix)]
fn agy_composer_text(tail: &[&str]) -> Option<String> {
    if let Some((top, bottom)) = agy_composer_bounds(tail) {
        let rows = &tail[top + 1..bottom];
        let mut draft = String::new();
        for (index, line) in rows.iter().enumerate() {
            let line = line.trim();
            let line = if index == 0 {
                line.strip_prefix(['❯', '›', '>', '»'])
                    .unwrap_or(line)
                    .trim()
            } else {
                line
            };
            if line.is_empty() {
                continue;
            }
            if !draft.is_empty() {
                draft.push('\n');
            }
            draft.push_str(line);
        }
        return if is_agy_placeholder(&draft) {
            Some(String::new())
        } else {
            Some(draft)
        };
    }
    let row = live_composer_signal(tail)?;
    let typed = tail[row]
        .trim_start()
        .trim_start_matches(|character| PROMPT_GLYPHS.contains(&character))
        .trim();
    if is_agy_placeholder(typed) {
        Some(String::new())
    } else {
        Some(typed.to_string())
    }
}

/// Read Antigravity CLI (`agy`)'s prompt box off its screen.
fn agy_composer(tail: &[&str]) -> Composer {
    if let Some((top, bottom)) = agy_composer_bounds(tail) {
        let rows = &tail[top + 1..bottom];
        let typed: String = rows
            .iter()
            .enumerate()
            .map(|(index, line)| {
                let line = line.trim();
                if index == 0 {
                    line.strip_prefix(['❯', '›', '>', '»'])
                        .unwrap_or(line)
                        .trim()
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let typed = typed.trim();
        return if is_agy_placeholder(typed) {
            Composer::Ready
        } else {
            Composer::Occupied
        };
    }
    let Some(row) = live_composer_signal(tail) else {
        return Composer::Absent;
    };
    let typed = tail[row]
        .trim_start()
        .trim_start_matches(|character| PROMPT_GLYPHS.contains(&character))
        .trim();
    if is_agy_placeholder(typed) {
        Composer::Ready
    } else {
        Composer::Occupied
    }
}

#[cfg(unix)]
fn pi_composer_text(tail: &[&str]) -> Option<String> {
    let row = live_composer_signal(tail)?;
    let typed = tail[row]
        .trim_start()
        .trim_start_matches(|character| PROMPT_GLYPHS.contains(&character))
        .trim();
    if typed.is_empty()
        || PI_PLACEHOLDERS
            .iter()
            .any(|placeholder| typed.starts_with(placeholder))
    {
        Some(String::new())
    } else {
        Some(typed.to_string())
    }
}

#[cfg(unix)]
fn opencode_composer_text(tail: &[&str]) -> Option<String> {
    let bottom = tail
        .iter()
        .rposition(|line| line.trim_start().starts_with("╹▀▀▀▀▀▀▀"))?;
    // Walk up through the box's left-border rows to the box top, exactly like
    // `opencode_composer`.
    let mut top = bottom;
    while top > 0 && tail[top - 1].trim_start().starts_with('┃') {
        top -= 1;
    }
    let mut rows: Vec<&str> = tail[top..bottom]
        .iter()
        .map(|line| line.trim_start().trim_start_matches('┃').trim())
        .collect();
    // The model status row (which may wrap) sits against the box bottom; peel
    // it off the way `opencode_composer` does, keeping only the input area.
    while rows.last().is_some_and(|row| {
        !row.is_empty() && !OPENCODE_PLACEHOLDERS.iter().any(|p| row.starts_with(p))
    }) {
        rows.pop();
    }
    let mut draft = String::new();
    for row in rows {
        if row.is_empty() {
            continue;
        }
        if OPENCODE_PLACEHOLDERS.iter().any(|p| row.starts_with(p)) {
            return Some(String::new());
        }
        if !draft.is_empty() {
            draft.push('\n');
        }
        draft.push_str(row);
    }
    if draft.is_empty() { None } else { Some(draft) }
}

#[cfg(unix)]
fn claude_composer_text(tail: &[&str]) -> Option<String> {
    let bottom = tail.iter().rposition(|line| is_rule(line))?;
    if tail.len() - bottom - 1 > CLAUDE_FOOTER_LINES {
        return None;
    }
    let top = tail[..bottom].iter().rposition(|line| is_rule(line))?;
    let rows = &tail[top + 1..bottom];
    if rows.is_empty() || rows.len() > CLAUDE_BOX_LINES {
        return None;
    }
    let mut draft = String::new();
    for (index, line) in rows.iter().enumerate() {
        let line = line.trim();
        let line = if index == 0 {
            line.strip_prefix(['❯', '›', '>']).unwrap_or(line).trim()
        } else {
            line
        };
        if line.is_empty() {
            continue;
        }
        if !draft.is_empty() {
            draft.push('\n');
        }
        draft.push_str(line);
    }
    if draft.is_empty() {
        Some(String::new())
    } else {
        Some(draft)
    }
}

#[cfg(unix)]
fn codex_composer_text(tail: &[&str]) -> Option<String> {
    let row = tail
        .iter()
        .rposition(|line| line.trim_start().starts_with('»'))?;
    let typed = tail[row].trim_start().trim_start_matches('»').trim();
    if typed.is_empty()
        || CODEX_PLACEHOLDERS
            .iter()
            .any(|placeholder| typed.starts_with(placeholder))
    {
        Some(String::new())
    } else {
        Some(typed.to_string())
    }
}

/// Read pi's prompt box off its screen.
///
/// pi draws a single-line composer right above its footer, prefixed with the
/// input glyph. While a select dialog — the model or effort picker, a theme
/// chooser — is up it replaces the composer with a choice list, and while a
/// turn runs it draws `Working… (esc to interrupt)` with no input line. Both
/// read as [`Composer::Absent`]: whatever is typed next would answer the
/// dialog or go to a shell rather than into pi's box.
fn pi_composer(tail: &[&str]) -> Composer {
    let Some(row) = live_composer_signal(tail) else {
        return Composer::Absent;
    };
    let typed = tail[row]
        .trim_start()
        .trim_start_matches(|character| PROMPT_GLYPHS.contains(&character))
        .trim();
    if typed.is_empty()
        || PI_PLACEHOLDERS
            .iter()
            .any(|placeholder| typed.starts_with(placeholder))
    {
        Composer::Ready
    } else {
        Composer::Occupied
    }
}

/// Read OpenCode's prompt box off its screen.
///
/// OpenCode draws the composer as a bordered box at the bottom of the screen:
/// `┃` rows over a `╹▀▀▀` bottom border, holding the placeholder or the typed
/// draft above a `Build · <model>` status line pinned to the box bottom. No
/// prompt glyph is drawn anywhere (unlike pi or Claude), so a glyph search
/// always read a live session as Absent — which left delivered messages
/// waiting in the outbox or stranded in the box. Read the box border instead.
///
/// Placeholder in the box (idle) → Ready. A running turn leaves the input row
/// empty with only the status line → Absent (the outbox drainer retries when
/// the turn ends and the placeholder returns). A real draft in the box →
/// Occupied, so nobody's typed sentence gets merged with a pasted message.
fn opencode_composer(tail: &[&str]) -> Composer {
    let Some(bottom) = tail
        .iter()
        .rposition(|line| line.trim_start().starts_with("╹▀▀▀▀▀▀▀"))
    else {
        return Composer::Absent;
    };
    // Walk up through the box's left-border rows; the first non-`┃` row above
    // (blank or transcript) marks the box top.
    let mut top = bottom;
    while top > 0 && tail[top - 1].trim_start().starts_with('┃') {
        top -= 1;
    }
    let mut rows: Vec<&str> = tail[top..bottom]
        .iter()
        .map(|line| line.trim_start().trim_start_matches('┃').trim())
        .collect();
    // The model status row (which may wrap) sits against the box bottom; peel
    // it off before reading the input area above it. Never peel a placeholder.
    while rows.last().is_some_and(|row| {
        !row.is_empty() && !OPENCODE_PLACEHOLDERS.iter().any(|p| row.starts_with(p))
    }) {
        rows.pop();
    }
    let mut occupied = false;
    for row in &rows {
        if row.is_empty() {
            continue;
        }
        if OPENCODE_PLACEHOLDERS.iter().any(|p| row.starts_with(p)) {
            return Composer::Ready;
        }
        occupied = true;
    }
    if occupied {
        Composer::Occupied
    } else {
        Composer::Absent
    }
}

/// The index in `tail` of the CLI's live prompt-glyph line, if one can be
/// told apart from a transcript row or a select list.
///
/// A transcript row carries the same glyph, but it scrolls above the composer
/// and is long; a select list's choice rows are prefixed `N. Option` with one
/// cursor row, which `dialog_question` reads as a question. So only a
/// glyph line that is within a couple of rows of the bottom of the screen —
/// where a live composer always sits — and that carries no numbered-option
/// shape counts.
fn live_composer_signal(tail: &[&str]) -> Option<usize> {
    let cursor = tail.len().saturating_sub(1);
    for (offset, line) in tail.iter().enumerate().rev() {
        // Do not reach past the last few rows a composer would live in.
        if cursor.saturating_sub(offset) > 4 {
            break;
        }
        if let Some(rest) = line
            .trim_start()
            .strip_prefix(|character: char| PROMPT_GLYPHS.contains(&character))
        {
            // A cursor on a numbered option is a select list, not a composer.
            if !looks_like_choice_row(rest) {
                return Some(offset);
            }
        }
    }
    None
}

/// Whether the text after a prompt glyph is a `N. Option` choice row — the
/// shape a select list paints under its cursor.
fn looks_like_choice_row(rest: &str) -> bool {
    let digits = rest
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .count();
    digits > 0
        && matches!(
            rest.trim_start().chars().nth(digits),
            Some('.') | Some(')') | Some(':')
        )
}

/// Claude Code fences its prompt between two full-width rules, with its hint
/// line below the lower one:
///
/// ```text
/// ────────────────────────────────────────
/// ❯ half a sentence nobody has sent yet
/// ────────────────────────────────────────
///   ⏵⏵ bypass permissions on · esc to interrupt
/// ```
fn claude_composer(tail: &[&str]) -> Composer {
    let Some(bottom) = tail.iter().rposition(|line| is_rule(line)) else {
        return Composer::Absent;
    };
    // A rule with a screenful under it is a separator in the transcript, not
    // the underside of the prompt.
    if tail.len() - bottom - 1 > CLAUDE_FOOTER_LINES {
        return Composer::Absent;
    }
    let Some(top) = tail[..bottom].iter().rposition(|line| is_rule(line)) else {
        return Composer::Absent;
    };
    let rows = &tail[top + 1..bottom];
    if rows.is_empty() || rows.len() > CLAUDE_BOX_LINES {
        return Composer::Absent;
    }
    let typed: String = rows
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let line = line.trim();
            if index == 0 {
                line.strip_prefix(['❯', '›', '>']).unwrap_or(line).trim()
            } else {
                line
            }
        })
        .collect();
    if typed.is_empty() {
        Composer::Ready
    } else {
        Composer::Occupied
    }
}

/// Codex draws its prompt on a `»` line above its own footer. `›` is not the
/// same thing: it marks a message already taken, and a dialog's choices.
fn codex_composer(tail: &[&str]) -> Composer {
    let Some(row) = tail
        .iter()
        .rposition(|line| line.trim_start().starts_with('»'))
    else {
        return Composer::Absent;
    };
    let typed = tail[row].trim_start().trim_start_matches('»').trim();
    if typed.is_empty()
        || CODEX_PLACEHOLDERS
            .iter()
            .any(|placeholder| typed.starts_with(placeholder))
    {
        Composer::Ready
    } else {
        Composer::Occupied
    }
}

fn is_rule(line: &str) -> bool {
    let line = line.trim();
    line.chars().count() >= RULE_MIN_LEN && line.chars().all(|character| character == '─')
}

/// The reason a waiting session reports when its screen draws no question it
/// can read: the state says it waits, and that is all that is known.
pub(crate) const WAITING_FOR_INPUT: &str = "waiting for input";

/// What is asked of tmux about a pane, in one line: the title the program in
/// it wrote, whether it is showing the cursor, whether it holds the alternate
/// screen, and when output last came out of its window (epoch seconds).
const PANE_SAMPLE_FORMAT: &str =
    "#{pane_title}\t#{cursor_flag}\t#{alternate_on}\t#{window_activity}";
/// How long the two samples are apart: long enough for a spinner to have
/// turned and a blinked title to have blinked.
const PANE_SAMPLE_GAP_SECS: &str = "0.6";

/// One reading of a tmux pane's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneSample {
    pub title: String,
    pub cursor_shown: bool,
    pub alternate_screen: bool,
    /// Epoch seconds of the window's last activity.
    pub activity: u64,
}

fn parse_pane_sample(line: &str) -> Option<PaneSample> {
    let mut fields = line.trim_end_matches(['\r', '\n']).rsplitn(4, '\t');
    let activity = fields.next()?.trim().parse().ok()?;
    let alternate_screen = fields.next()?.trim() == "1";
    let cursor_shown = fields.next()?.trim() != "0";
    let title = fields.next().unwrap_or_default().to_string();
    Some(PaneSample {
        title,
        cursor_shown,
        alternate_screen,
        activity,
    })
}

/// [`crate::activity::agent_status`] over two tmux readings: a spinner at the
/// head of the title is a turn running; a hidden cursor is a dialog holding
/// the keyboard, on a runtime that shows the cursor at its prompt box at all;
/// a title that changed between the readings without a spinner is being
/// blinked at whoever is looking; and, with the cursor shown, output in the
/// last couple of seconds is a turn. The cursor is read before that output
/// because a dialog that repaints itself — Claude Code redraws its own about
/// twice a second — keeps `window_activity` fresh for as long as it waits, so
/// freshness outranking the cursor read a stalled question as a running turn.
pub(crate) fn tmux_pane_status(
    kind: AgentKind,
    first: &PaneSample,
    second: &PaneSample,
    now: u64,
) -> Status {
    if title_has_spinner(&second.title) {
        return Status::Working;
    }
    // pi draws its own cursor and never shows the terminal's, so a hidden
    // cursor says nothing about it.
    if !second.cursor_shown && kind != AgentKind::Pi && kind != AgentKind::Terminal {
        return Status::Waiting;
    }
    if now.saturating_sub(second.activity) <= 2 {
        return Status::Working;
    }
    if first.title != second.title {
        return Status::Waiting;
    }
    Status::Idle
}

fn parse_history_matches(output: &str) -> Vec<HistoryMatch> {
    output
        .lines()
        .filter_map(|line| {
            let (recap, rest) = if let Some(rest) = line.strip_prefix("__AD_RECAP__") {
                (true, rest)
            } else {
                (false, line.strip_prefix("__AD_HISTORY__")?)
            };
            let (number, text) = rest.split_once('\t')?;
            Some(HistoryMatch {
                recap,
                line_number: number.parse().ok()?,
                text: sanitize_field(text),
            })
        })
        .collect()
}

fn parse_directory_listing(output: &[u8]) -> Result<DirectoryListing> {
    let Some(newline) = output.iter().position(|byte| *byte == b'\n') else {
        bail!("directory listing did not include its canonical path");
    };
    let path = String::from_utf8_lossy(&output[..newline])
        .trim()
        .to_string();
    let mut directories: Vec<_> = output[newline + 1..]
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).to_string())
        .filter_map(|entry| entry.strip_prefix("./").map(str::to_string))
        .filter(|entry| !entry.is_empty() && !entry.contains('/'))
        .collect();
    directories.sort_by_key(|entry| entry.to_lowercase());
    directories.dedup();
    Ok(DirectoryListing { path, directories })
}

fn parse_file_listing(output: &[u8]) -> Result<FileListing> {
    let mut fields = output.split(|byte| *byte == 0);
    let path = fields
        .next()
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).to_string())
        .context("file listing did not include its canonical path")?;
    let values: Vec<_> = fields.filter(|field| !field.is_empty()).collect();
    if values.len() % 4 != 0 {
        bail!("file listing returned incomplete metadata");
    }
    let mut entries = Vec::new();
    for fields in values.chunks_exact(4) {
        let (kind, symlink) = match fields[0] {
            b"d" => (FileEntryKind::Directory, false),
            b"f" => (FileEntryKind::File, false),
            b"D" => (FileEntryKind::Directory, true),
            b"F" => (FileEntryKind::File, true),
            // "l" is what older targets emit for any link, resolved or not.
            b"O" | b"l" => (FileEntryKind::Other, true),
            _ => (FileEntryKind::Other, false),
        };
        let size = String::from_utf8_lossy(fields[1]).parse().unwrap_or(0);
        let mtime = String::from_utf8_lossy(fields[2]).parse().unwrap_or(0);
        let name = String::from_utf8_lossy(fields[3]).to_string();
        if name.is_empty() || name.contains('/') {
            continue;
        }
        entries.push(FileEntry {
            path: remote_child_path(&path, &name),
            name,
            kind,
            symlink,
            size,
            mtime,
        });
    }
    entries.sort_by(|left, right| {
        (left.kind != FileEntryKind::Directory)
            .cmp(&(right.kind != FileEntryKind::Directory))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(FileListing {
        path,
        entries,
        truncated: false,
    })
}

/// The shell fallback's file preview: NUL-separated metadata followed by the
/// body, used when no companion bridge can answer. `tail` reads the end of the
/// file instead of its beginning; the fifth header field then means "the body
/// starts mid-file" rather than "the body stops before the end", which the
/// caller remaps.
fn preview_script(path: &str, limit: u64, tail: bool) -> String {
    let quoted = shell_quote(path);
    let body = if tail {
        r#"if tail -c 1 </dev/null >/dev/null 2>&1; then
                        tail -c "$limit" < "$path"
                    else
                        tail -n 20 -- "$path" | head -c "$limit"
                    fi"#
    } else {
        r#"if head -c 1 </dev/null >/dev/null 2>&1; then
                        head -c "$limit" < "$path"
                    else
                        cat -- "$path"
                    fi"#
    };
    format!(
        r#"path={quoted}
            test -f "$path" || {{ printf 'not a regular file\n' >&2; exit 2; }}
            size=$(stat -c %s -- "$path" 2>/dev/null || stat -f %z "$path" 2>/dev/null || wc -c < "$path" | tr -d '[:space:]')
            if command -v file >/dev/null 2>&1; then
                mime=$(file -b --mime-type -- "$path" 2>/dev/null || printf application/octet-stream)
                description=$(file -b -- "$path" 2>/dev/null || true)
            else
                mime=
                description=
            fi
            lower=$(printf '%s' "$path" | tr '[:upper:]' '[:lower:]')
            case "$lower" in
                *.md|*.markdown|*.mdown|*.mkd) kind=markdown ;;
                *.png|*.jpg|*.jpeg|*.gif|*.webp|*.bmp|*.ico|*.tif|*.tiff|*.pnm|*.pbm|*.pgm|*.ppm|*.qoi) kind=image ;;
                *.mp3|*.wav|*.flac|*.aac|*.m4a|*.ogg|*.opus) kind=audio ;;
                *.mp4|*.m4v|*.mov|*.mkv|*.webm|*.avi|*.mpeg|*.mpg) kind=video ;;
                *) case "$mime" in
                    text/*|application/json|application/xml|application/javascript|application/x-sh|application/toml) kind=text ;;
                    image/*) kind=image ;;
                    audio/*) kind=audio ;;
                    video/*) kind=video ;;
                    *) kind=binary ;;
                esac ;;
            esac
            if [ "$kind" = binary ] && {{ [ ! -s "$path" ] || {{ command -v grep >/dev/null 2>&1 && LC_ALL=C grep -Iq . "$path"; }}; }}; then
                kind=text
                [ -n "$mime" ] || mime=text/plain
            fi
            limit={limit}
            truncated=0
            case "$kind" in
                text|markdown) [ "${{size:-0}}" -gt "$limit" ] 2>/dev/null && truncated=1 ;;
            esac
            printf '%s\0%s\0%s\0%s\0%s\0' "$path" "$mime" "$kind" "$size" "$truncated"
            case "$kind" in
                text|markdown)
                    {body} ;;
                audio|video)
                    if command -v ffprobe >/dev/null 2>&1; then
                        ffprobe -v error -show_entries format=format_name,duration,size,bit_rate:stream=index,codec_name,codec_type,width,height,sample_rate,channels -of default=noprint_wrappers=1 -- "$path" 2>&1 | head -n 160
                    else
                        printf '%s\n' "$description"
                        printf 'ffprobe is not installed on the target\n'
                    fi ;;
                *) printf '%s\n' "$description" ;;
            esac"#
    )
}

fn parse_file_preview(output: &[u8]) -> Result<FilePreview> {
    let mut fields = output.splitn(6, |byte| *byte == 0);
    let path = fields
        .next()
        .map(|value| String::from_utf8_lossy(value).to_string())
        .context("file preview did not include a path")?;
    let mime = fields
        .next()
        .map(|value| String::from_utf8_lossy(value).to_string())
        .context("file preview did not include a MIME type")?;
    let kind = match fields.next().map(String::from_utf8_lossy).as_deref() {
        Some("text") => FilePreviewKind::Text,
        Some("markdown") => FilePreviewKind::Markdown,
        Some("image") => FilePreviewKind::Image,
        Some("audio") => FilePreviewKind::Audio,
        Some("video") => FilePreviewKind::Video,
        Some("binary") => FilePreviewKind::Binary,
        _ => bail!("file preview returned an unknown type"),
    };
    let size = fields
        .next()
        .map(String::from_utf8_lossy)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let truncated = fields.next().is_some_and(|value| value == b"1");
    let content = fields
        .next()
        .map(|value| String::from_utf8_lossy(value).to_string())
        .unwrap_or_default()
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\r' | '\t'))
        .collect();
    Ok(FilePreview {
        path,
        mime,
        kind,
        size,
        content,
        truncated,
        starts_mid_file: false,
    })
}

fn remote_child_path(directory: &str, name: &str) -> String {
    if directory == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", directory.trim_end_matches('/'))
    }
}

fn relative_search_path(root: &str, path: &str) -> String {
    if root == "/" {
        path.trim_start_matches('/').to_string()
    } else {
        path.strip_prefix(root.trim_end_matches('/'))
            .unwrap_or(path)
            .trim_start_matches('/')
            .to_string()
    }
}

fn filename_matches_pattern(filename: &str, pattern: &str) -> bool {
    let filename = filename.to_lowercase();
    let pattern = pattern.to_lowercase();
    if !pattern.contains('*') {
        return filename.contains(&pattern);
    }

    let text: Vec<_> = filename.chars().collect();
    let mut previous = vec![false; text.len() + 1];
    previous[0] = true;
    let mut previous_was_star = false;
    for token in pattern.chars() {
        if token == '*' && previous_was_star {
            continue;
        }
        let mut current = vec![false; text.len() + 1];
        if token == '*' {
            current[0] = previous[0];
            for index in 1..=text.len() {
                current[index] = previous[index] || current[index - 1];
            }
        } else {
            for index in 1..=text.len() {
                current[index] = previous[index - 1] && text[index - 1] == token;
            }
        }
        previous = current;
        previous_was_star = token == '*';
    }
    previous[text.len()]
}

/// The name an upload should take in a directory that already holds `taken`.
///
/// Names chosen here are recorded, so a batch of drops that collide with each
/// other still lands as separate files rather than overwriting one another.
fn unique_upload_name(taken: &mut HashSet<String>, name: &str) -> String {
    let chosen = if taken.contains(name) {
        let path = Path::new(name);
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.to_string());
        let extension = path.extension().map(|value| value.to_string_lossy());
        (1..10_000)
            .map(|index| match &extension {
                Some(extension) => format!("{stem} ({index}).{extension}"),
                None => format!("{stem} ({index})"),
            })
            .find(|candidate| !taken.contains(candidate))
            .unwrap_or_else(|| format!("{stem}-{}", std::process::id()))
    } else {
        name.to_string()
    };
    taken.insert(chosen.clone());
    chosen
}

fn unique_destination(directory: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let original = directory.join(name);
    if !original.exists() {
        return original;
    }
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .unwrap_or(name)
        .to_string_lossy()
        .to_string();
    let extension = path.extension().map(|value| value.to_string_lossy());
    for index in 1..10_000 {
        let candidate = if let Some(extension) = &extension {
            directory.join(format!("{stem} ({index}).{extension}"))
        } else {
            directory.join(format!("{stem} ({index})"))
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    directory.join(format!("{stem}-{}", std::process::id()))
}

/// How many conversations a resume listing asks each runtime for: more than a
/// picker shows at once, and few enough that a folder used for years answers
/// quickly.
const RESUME_LISTED: usize = 64;

fn parse_resume_candidates(kind: AgentKind, path: &str, output: &str) -> Vec<ResumeCandidate> {
    let mut titles = HashMap::new();
    let chunks: Vec<_> = output.split('\u{1e}').collect();
    for chunk in &chunks {
        let Some(index) = chunk.strip_prefix("INDEX\n") else {
            continue;
        };
        for value in index.lines().filter_map(parse_json_line) {
            if let (Some(id), Some(title)) = (
                value.get("id").and_then(Value::as_str),
                value.get("thread_name").and_then(Value::as_str),
            ) {
                titles.insert(id.to_string(), title.to_string());
            }
        }
    }

    let normalized_path = normalize_path(path);
    let mut candidates = HashMap::<String, ResumeCandidate>::new();
    for chunk in chunks {
        let Some(session) = chunk.strip_prefix("SESSION\n") else {
            continue;
        };
        let (source_path, session) = match session.split_once('\n') {
            Some((first, _)) if first.starts_with('{') => ("", session),
            Some(parts) => parts,
            None => ("", session),
        };
        let candidate = match kind {
            AgentKind::Codex => parse_codex_resume(session, &normalized_path, source_path, &titles),
            AgentKind::Claude => parse_claude_resume(session, &normalized_path, source_path),
            AgentKind::Pi => parse_pi_resume(session, &normalized_path, source_path),
            _ => None,
        };
        if let Some(candidate) = candidate {
            candidates
                .entry(candidate.id.clone())
                .and_modify(|existing| {
                    if candidate.updated_at > existing.updated_at {
                        *existing = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
    }
    let mut candidates: Vec<_> = candidates.into_values().collect();
    candidates.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    candidates.truncate(50);
    candidates
}

fn parse_codex_resume(
    session: &str,
    path: &str,
    source_path: &str,
    titles: &HashMap<String, String>,
) -> Option<ResumeCandidate> {
    let mut id = None;
    let mut cwd = None;
    let mut updated_at = String::new();
    let mut first_message = None;
    let mut last_message = None;
    let mut fallback_first = None;
    let mut fallback_last = None;
    for value in session.lines().filter_map(parse_json_line) {
        if let Some(ts) = value
            .get("timestamp")
            .and_then(Value::as_str)
            .filter(|ts| !ts.is_empty())
            && ts > updated_at.as_str()
        {
            updated_at = ts.to_string();
        }
        match value.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                let payload = value.get("payload")?;
                if payload
                    .get("source")
                    .and_then(|source| source.get("subagent"))
                    .is_some()
                {
                    return None;
                }
                id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                cwd = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(normalize_path);
                updated_at = payload
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
            }
            Some("event_msg") => {
                let payload = value.get("payload");
                if payload
                    .and_then(|payload| payload.get("type"))
                    .and_then(Value::as_str)
                    == Some("user_message")
                {
                    let message = payload
                        .and_then(|payload| payload.get("message"))
                        .and_then(Value::as_str)
                        .map(clean_recap)
                        .filter(|message| crate::native_history::is_spoken(message));
                    if let Some(message) = message {
                        first_message.get_or_insert_with(|| message.clone());
                        last_message = Some(message);
                    }
                }
            }
            Some("response_item") => {
                let payload = value.get("payload");
                if payload
                    .and_then(|payload| payload.get("role"))
                    .and_then(Value::as_str)
                    == Some("user")
                {
                    let message = payload
                        .and_then(|payload| payload.get("content"))
                        .and_then(extract_message_text)
                        .map(|message| clean_recap(&message))
                        .filter(|message| crate::native_history::is_spoken(message));
                    if let Some(message) = message {
                        fallback_first.get_or_insert_with(|| message.clone());
                        fallback_last = Some(message);
                    }
                }
            }
            _ => {}
        }
    }
    let id = id?;
    if cwd.as_deref() != Some(path) {
        return None;
    }
    let recap = titles
        .get(&id)
        .cloned()
        .map(|title| clean_recap(&title))
        .filter(|title| !title.is_empty());
    Some(ResumeCandidate {
        id,
        kind: AgentKind::Codex,
        source_path: source_path.to_string(),
        recap,
        first_message: first_message.or(fallback_first),
        last_message: last_message.or(fallback_last),
        updated_at,
    })
}

fn parse_claude_resume(session: &str, path: &str, source_path: &str) -> Option<ResumeCandidate> {
    let mut id = None;
    let mut cwd = None;
    let mut updated_at = String::new();
    let mut first_message = None;
    let mut last_message = None;
    let mut title = None;
    let mut legacy_title = None;
    for value in session.lines().filter_map(parse_json_line) {
        // A subagent's transcript is filed beside its parent's, under the same
        // folder and stamped with the *parent's* session id. Read as a
        // conversation of its own it becomes a candidate that answers to the
        // parent's id while carrying a subagent's words and pointing at a file
        // nothing can be resumed from — and, being newer, it wins the dedup
        // against the real conversation. So a sidechain line contributes
        // nothing: a file that is all sidechain never gets an id and drops out
        // here, while a parent that recorded its subagents inline keeps its
        // own account of itself.
        if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if id.is_none() {
            id = value
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if cwd.is_none() {
            cwd = value.get("cwd").and_then(Value::as_str).map(normalize_path);
        }
        if let Some(timestamp) = value.get("timestamp").and_then(Value::as_str)
            && timestamp > updated_at.as_str()
        {
            updated_at = timestamp.to_string();
        }
        // The name is rewritten as the conversation goes on, so the last one
        // in the file is the one that describes it now.
        if let Some(named) = crate::native_history::claude_ai_title(&value) {
            let named = clean_recap(named);
            if !named.is_empty() {
                title = Some(named);
            }
        }
        if legacy_title.is_none() {
            legacy_title = crate::native_history::claude_legacy_title(&value)
                .map(clean_recap)
                .filter(|title| !title.is_empty());
        }
        if value.get("type").and_then(Value::as_str) == Some("user") {
            let message = value
                .get("message")
                .and_then(|message| message.get("content"))
                .and_then(extract_message_text)
                .map(|message| clean_recap(&message))
                .filter(|message| crate::native_history::is_spoken(message));
            if let Some(message) = message {
                first_message.get_or_insert_with(|| message.clone());
                last_message = Some(message);
            }
        }
    }
    if cwd.as_deref() != Some(path) {
        return None;
    }
    Some(ResumeCandidate {
        id: id?,
        kind: AgentKind::Claude,
        source_path: source_path.to_string(),
        recap: title.or(legacy_title),
        first_message,
        last_message,
        updated_at,
    })
}

fn parse_pi_resume(session: &str, path: &str, source_path: &str) -> Option<ResumeCandidate> {
    let mut id = None;
    let mut cwd = None;
    let mut updated_at = String::new();
    let mut title = None;
    let mut first_message = None;
    let mut last_message = None;
    for value in session.lines().filter_map(parse_json_line) {
        if let Some(timestamp) = value.get("timestamp").and_then(Value::as_str)
            && timestamp > updated_at.as_str()
        {
            updated_at = timestamp.to_string();
        }
        match value.get("type").and_then(Value::as_str) {
            Some("session") => {
                id = value.get("id").and_then(Value::as_str).map(str::to_string);
                cwd = value.get("cwd").and_then(Value::as_str).map(normalize_path);
            }
            // The name can be written again whenever it changes, so the last
            // one wins.
            Some("session_info") => {
                if let Some(named) = crate::native_history::pi_session_name(&value) {
                    let named = clean_recap(named);
                    if !named.is_empty() {
                        title = Some(named);
                    }
                }
            }
            Some("message") => {
                // A tool's answer is filed as a message too, under a role of
                // its own; only what the person typed is worth showing here.
                let message = value.get("message");
                if message
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    != Some("user")
                {
                    continue;
                }
                let text = message
                    .and_then(|message| message.get("content"))
                    .and_then(extract_message_text)
                    .map(|text| clean_recap(&text))
                    .filter(|text| crate::native_history::is_spoken(text));
                if let Some(text) = text {
                    first_message.get_or_insert_with(|| text.clone());
                    last_message = Some(text);
                }
            }
            _ => {}
        }
    }
    if cwd.as_deref() != Some(path) {
        return None;
    }
    Some(ResumeCandidate {
        id: id?,
        kind: AgentKind::Pi,
        source_path: source_path.to_string(),
        recap: title,
        first_message,
        last_message,
        updated_at,
    })
}

/// One row of OpenCode's answer as a conversation that could be resumed, or
/// nothing if it was held somewhere else.
///
/// The source path is left empty on purpose. Every other runtime can point at
/// the file it wrote, and a reader - a person, or an agent of another kind
/// being handed this conversation as context - can go and read it. OpenCode's
/// is a row in a store that also holds its credentials, so there is no path
/// here worth giving out, and what needs the conversation asks OpenCode for it
/// by id.
fn parse_opencode_resume(row: &Value, path: &str) -> Option<ResumeCandidate> {
    if row
        .get("directory")
        .and_then(Value::as_str)
        .map(normalize_path)
        .as_deref()
        != Some(path)
    {
        return None;
    }
    let said = |field: &str| {
        row.get(field)
            .and_then(Value::as_str)
            .map(clean_recap)
            .filter(|text| crate::native_history::is_spoken(text))
    };
    Some(ResumeCandidate {
        id: row.get("id").and_then(Value::as_str)?.to_string(),
        kind: AgentKind::OpenCode,
        source_path: String::new(),
        recap: crate::native_history::opencode_title(row).map(clean_recap),
        first_message: said("first_text"),
        last_message: said("last_text"),
        updated_at: crate::native_history::iso_timestamp(
            row.get("updated").and_then(Value::as_u64).unwrap_or(0),
        ),
    })
}

fn parse_agy_resumes(path: &str, raw: &str) -> Vec<ResumeCandidate> {
    let mut home = String::new();
    let mut history = "";
    for chunk in raw.split('\x1e') {
        if let Some(rest) = chunk.strip_prefix("HOME\n") {
            home = rest.trim().to_string();
        } else if let Some(rest) = chunk.strip_prefix("HISTORY\n") {
            history = rest;
        }
    }
    let normalized_path = normalize_path(path);
    let mut by_id: HashMap<String, (u64, Option<String>, Option<String>)> = HashMap::new();
    for value in history.lines().filter_map(parse_json_line) {
        let Some(id) = value.get("conversationId").and_then(Value::as_str) else {
            continue;
        };
        if id.trim().is_empty() {
            continue;
        }
        let workspace = value
            .get("workspace")
            .and_then(Value::as_str)
            .map(normalize_path);
        if workspace.as_deref() != Some(normalized_path.as_str()) {
            continue;
        }
        let timestamp = value.get("timestamp").and_then(Value::as_u64).unwrap_or(0);
        let is_slash = value.get("type").and_then(Value::as_str) == Some("slash_command");
        let display = (!is_slash)
            .then(|| value.get("display").and_then(Value::as_str))
            .flatten()
            .map(clean_recap)
            .filter(|text| crate::native_history::is_spoken(text));
        let entry = by_id
            .entry(id.to_string())
            .or_insert_with(|| (timestamp, None, None));
        if timestamp > entry.0 {
            entry.0 = timestamp;
        }
        if let Some(text) = display {
            if entry.1.is_none() {
                entry.1 = Some(text.clone());
            }
            entry.2 = Some(text);
        }
    }
    let mut candidates: Vec<ResumeCandidate> = by_id
        .into_iter()
        .map(|(id, (updated_ms, first_message, last_message))| {
            let source_path = if home.is_empty() {
                String::new()
            } else {
                format!("{home}/.gemini/antigravity-cli/brain/{id}/.system_generated/logs/transcript.jsonl")
            };
            ResumeCandidate {
                id,
                kind: AgentKind::Agy,
                source_path,
                recap: None,
                first_message,
                last_message,
                updated_at: crate::native_history::iso_timestamp(updated_ms),
            }
        })
        .collect();
    candidates.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    candidates.truncate(50);
    candidates
}

fn parse_json_line(line: &str) -> Option<Value> {
    serde_json::from_str(line).ok()
}

fn extract_message_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    let parts = value.as_array()?.iter().filter_map(|part| {
        part.get("text")
            .or_else(|| part.get("content"))
            .and_then(Value::as_str)
    });
    Some(parts.collect::<Vec<_>>().join(" "))
}

fn clean_recap(value: &str) -> String {
    let flattened = value.split_whitespace().collect::<Vec<_>>().join(" ");
    flattened.chars().take(180).collect()
}

fn normalize_path(value: &str) -> String {
    if value == "/" {
        "/".into()
    } else {
        value.trim_end_matches('/').to_string()
    }
}

fn login_shell_command(command: &str) -> String {
    format!("\"${{SHELL:-/bin/sh}}\" -lc {}", shell_quote(command))
}

fn command_line(
    command: &CommandConfig,
    kind: AgentKind,
    temporary: bool,
    resume_id: Option<&str>,
    initial_prompt: Option<&str>,
) -> String {
    let args = launch_arguments(command, kind, temporary, resume_id, initial_prompt);
    let mut values = Vec::with_capacity(args.len() + 1);
    values.push(command.command.as_str());
    values.extend(args.iter().map(String::as_str));
    shell_join(&values)
}

/// A fresh daemon session id and the launch timestamp it embeds. Shared with
/// the control surface so a session launched over MCP is indistinguishable
/// from one launched by the dashboard.
pub(crate) fn new_daemon_session_id(kind: AgentKind, temporary: bool) -> (String, u64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let sequence = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let session_id = format!(
        "{DAEMON_SESSION_PREFIX}{}{}-{now}-{}-{sequence}",
        if temporary {
            TEMPORARY_SESSION_MARKER
        } else {
            ""
        },
        kind.as_str(),
        std::process::id()
    );
    (session_id, now)
}

pub(crate) fn launch_arguments(
    command: &CommandConfig,
    kind: AgentKind,
    temporary: bool,
    resume_id: Option<&str>,
    initial_prompt: Option<&str>,
) -> Vec<String> {
    let mut args = command.args.clone();
    // Nobody is sitting in front of a session muxloom starts, so the runtime is
    // asked to run unattended unless the configured arguments already choose a
    // mode. Like the flags below, this must precede Codex's `resume`
    // subcommand, so it goes on first.
    if let Some(unattended) = missing_unattended_arguments(kind, &command.command, &args) {
        args.extend(unattended.iter().map(|argument| (*argument).to_string()));
    }
    // Keep this session-local instead of changing the user's global Codex
    // configuration. The flag must precede the `resume` subcommand.
    if kind == AgentKind::Codex
        && !args
            .iter()
            .any(|argument| argument == CODEX_NO_ALT_SCREEN_ARG)
    {
        args.push(CODEX_NO_ALT_SCREEN_ARG.into());
    }
    if kind == AgentKind::Codex
        && temporary
        && !args.iter().any(|argument| {
            argument == CODEX_NO_HISTORY_CONFIG
                || argument.strip_prefix("-c=") == Some(CODEX_NO_HISTORY_CONFIG)
        })
    {
        args.extend(["-c".into(), CODEX_NO_HISTORY_CONFIG.into()]);
    }
    // What Codex is doing is read off its terminal title and its
    // notifications (see `crate::activity`), and it writes neither unless
    // asked. Session-local, like the rest: the user's own config is not
    // touched, and a config that already speaks to either is left to say
    // what it says.
    if kind == AgentKind::Codex {
        for (setting, value) in CODEX_TERMINAL_CONFIG {
            if !args.iter().any(|argument| {
                argument
                    .trim_start_matches("-c=")
                    .trim_start()
                    .starts_with(setting)
            }) {
                args.extend(["-c".into(), format!("{setting}={value}")]);
            }
        }
    }
    if let Some(resume_id) = resume_id {
        match kind {
            AgentKind::Codex => args.extend(["resume".into(), resume_id.into()]),
            AgentKind::Claude | AgentKind::Agy => {
                args.extend(["--resume".into(), resume_id.into()])
            }
            AgentKind::Pi | AgentKind::OpenCode => {
                args.extend(["--session".into(), resume_id.into()])
            }
            // Only a runtime that remembers its own conversations hands back a
            // resume id.
            AgentKind::Terminal => {}
        }
    }
    if resume_id.is_none()
        && kind != AgentKind::Terminal
        // OpenCode reads its first positional argument as the project
        // directory — a prompt lands there as a path, and the session dies on
        // `Failed to change directory` (or `ENAMETOOLONG` for a long one). Its
        // prompt travels to the daemon instead and is typed in once the session
        // draws its box; see `launch_seed`.
        && kind != AgentKind::OpenCode
        && let Some(prompt) = initial_prompt
    {
        if kind == AgentKind::Agy {
            // Antigravity CLI parses bare positional words as subcommands; its
            // interactive initial prompt takes `--prompt-interactive`.
            args.extend(["--prompt-interactive".into(), prompt.into()]);
        } else {
            args.push(prompt.into());
        }
    }
    args
}

/// Whether a configured argument is the named flag, written either way round:
/// `--sandbox read-only` and `--sandbox=read-only` are the same decision, and
/// a default that only recognised one of them would quietly override the other.
fn argument_is(argument: &str, flag: &str) -> bool {
    argument == flag
        || argument
            .split_once('=')
            .is_some_and(|(name, _)| name == flag)
}

/// The prompt a launch wants typed into the session once it is ready, rather
/// than passed on the command line. Only OpenCode needs this today, because
/// only its CLI reads a positional argument as something other than a prompt.
pub(crate) fn launch_seed(
    kind: AgentKind,
    resume_id: Option<&str>,
    initial_prompt: Option<&str>,
) -> Option<String> {
    (kind == AgentKind::OpenCode && resume_id.is_none())
        .then(|| initial_prompt.unwrap_or_default().trim())
        .filter(|prompt| !prompt.is_empty())
        .map(str::to_string)
}

fn interactive_shell_command(command: &str) -> String {
    format!("exec {}", login_shell_command(command))
}

fn environment_exports(environment: &[(String, String)]) -> String {
    let mut script = "export PATH=\"$HOME/.local/bin:$PATH\";".to_string();
    for (name, value) in environment {
        script.push_str(" export ");
        script.push_str(name);
        script.push('=');
        script.push_str(&shell_quote(value));
        script.push(';');
    }
    script
}

fn find_local_native_executable(command: &str) -> Option<PathBuf> {
    let output = Command::new("sh")
        .args(["-lc", &format!("command -v {}", shell_quote(command))])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = PathBuf::from(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()?
            .trim(),
    );
    let path = fs::canonicalize(path).ok()?;
    let magic = fs::read(&path).ok()?;
    let native = magic.starts_with(b"\x7fELF")
        || magic.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
        || magic.starts_with(&[0xfe, 0xed, 0xfa, 0xcf])
        || magic.starts_with(&[0xca, 0xfe, 0xba, 0xbe])
        || magic.starts_with(b"MZ");
    native.then_some(path)
}

/// Whether the copy of this runtime on the controller's own PATH is a thing
/// that would still work somewhere else. Pi's executable is only half of a Pi:
/// its themes, assets and modules sit beside it, so what is on PATH is never
/// worth copying and the package has to be fetched instead.
fn local_runtime_can_copy(kind: AgentKind, binary: &Path) -> bool {
    match kind {
        AgentKind::Pi => false,
        AgentKind::Codex => {
            std::env::consts::OS != "linux" || find_codex_resource(binary, "bwrap").is_some()
        }
        _ => true,
    }
}

fn find_codex_resource(binary: &Path, name: &str) -> Option<PathBuf> {
    for ancestor in binary.parent()?.ancestors().take(7) {
        for relative in [
            PathBuf::from("codex-resources").join(name),
            PathBuf::from("codex-path").join(name),
            PathBuf::from("path").join(name),
        ] {
            let candidate = ancestor.join(relative);
            if candidate.is_file() {
                return fs::canonicalize(candidate).ok();
            }
        }
    }
    None
}

fn expand_home_path(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else if Path::new(value).is_relative() {
        home.join(value)
    } else {
        PathBuf::from(value)
    }
}

fn normalize_arch(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" | "arm64" => "aarch64",
        _ => "unknown",
    }
}

fn daemon_agent_session(target_id: &str, session: DaemonSession) -> Option<AgentSession> {
    let kind = AgentKind::from_str(&session.kind).ok()?;
    Some(AgentSession {
        id: session.id,
        target_id: target_id.into(),
        kind,
        path: session.path,
        label: session.label,
        created_at: session.created_at,
        archived_at: session.archived_at,
        dead: session.dead || session.archived,
        pid: session.pid,
        working: session.working,
        needs_attention: session.needs_attention,
        attention_reason: session.attention_reason,
        recap: session.recap,
        title: session.title,
        // The seed stands in until the daemon has matched a transcript: it is
        // the id the launch was told to reopen, so it names the same
        // conversation the match will land on.
        thread: session.thread.or(session.seed),
        parent: session.parent,
        used_at: session.used_at,
        profile: session.profile,
        profile_auto: session.profile_auto,
    })
}

/// The listing with every record whose conversation moved on to another
/// listed record left out. A resume that minted a fresh number wrote on the
/// old record where the conversation went, and both then sat in the list -
/// the archive showing a session that was, by its own account, somewhere
/// else. The record itself stays on the machine: its capture is still
/// searchable, and the daemon still reads its alias.
fn without_superseded(sessions: Vec<DaemonSession>) -> Vec<DaemonSession> {
    let listed: HashSet<&str> = sessions.iter().map(|session| session.id.as_str()).collect();
    // Only a record that has stopped can be superseded: a running session is
    // nobody's past, whatever its record says it was once resumed as.
    let superseded: HashSet<String> = sessions
        .iter()
        .filter(|session| session.dead || session.archived)
        .filter(|session| {
            session
                .resumed_to
                .as_deref()
                .is_some_and(|successor| successor != session.id && listed.contains(successor))
        })
        .map(|session| session.id.clone())
        .collect();
    sessions
        .into_iter()
        .filter(|session| !superseded.contains(&session.id))
        .collect()
}

/// The installed runtimes as a comma-separated list, for the debug log.
fn describe_runtimes(probe: &Probe) -> String {
    probe
        .runtimes
        .iter()
        .map(|kind| kind.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_discovery(target_id: &str, output: &str) -> Result<(Probe, Vec<AgentSession>)> {
    let mut probe = Probe::default();
    let mut sessions = Vec::new();
    for line in output.lines() {
        // `<runtime>=0|1` lines answer the executable probe; everything else
        // is a tab-separated pane record.
        if !line.contains('\t')
            && let Some((name, flag)) = line.split_once('=')
            && matches!(flag, "0" | "1")
        {
            let present = flag == "1";
            if name == "tmux" {
                probe.tmux = present;
            } else if let Ok(kind) = AgentKind::from_str(name) {
                probe.set(kind, present);
            }
            continue;
        }
        match line {
            line if is_managed_session_id(line.split('\t').next().unwrap_or_default()) => {
                let fields: Vec<_> = line.split('\t').collect();
                if fields.len() < 11 {
                    continue;
                }
                let metadata = if fields[1].is_empty() {
                    (&fields[5..9], 9, 10)
                } else {
                    (&fields[1..5], 9, 10)
                };
                let Ok(kind) = AgentKind::from_str(metadata.0[0]) else {
                    continue;
                };
                sessions.push(AgentSession {
                    id: sanitize_field(fields[0]),
                    target_id: target_id.into(),
                    kind,
                    path: sanitize_field(metadata.0[1]),
                    label: sanitize_field(metadata.0[2]),
                    created_at: metadata.0[3].parse().unwrap_or(0),
                    // A tmux pane keeps no account of when it ended.
                    archived_at: None,
                    dead: fields[metadata.1] == "1",
                    pid: fields[metadata.2].parse().ok(),
                    working: false,
                    needs_attention: false,
                    attention_reason: None,
                    recap: None,
                    // A pane record carries what tmux was told at launch and
                    // nothing the runtime has said since.
                    title: None,
                    thread: None,
                    parent: None,
                    used_at: None,
                    profile: None,
                    profile_auto: false,
                });
            }
            _ => {}
        }
    }
    Ok((probe, sessions))
}

/// Put the tmux sessions a daemon-served listing left out back into it.
///
/// Only the ones still running: a dead pane on a machine that has moved to a
/// daemon is the remains of a backend it no longer uses, and nothing sweeps
/// those away, so showing them would grow a column of rows that mean nothing
/// and never leave. What matters is that no *live* agent is missing, because
/// that is the one a person meant to stop.
fn merge_stranded_tmux_sessions(sessions: &mut Vec<AgentSession>, stranded: Vec<AgentSession>) {
    for session in stranded {
        if session.dead || sessions.iter().any(|known| known.id == session.id) {
            continue;
        }
        sessions.push(session);
    }
}

fn sanitize_field(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

fn ensure_success(output: &Output, action: &str) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(anyhow!(
        "{action} failed ({}): {}",
        output.status,
        if stderr.is_empty() {
            "no error output"
        } else {
            &stderr
        }
    ))
}

/// The newest `wanted` rows of a page that hold something to read.
fn newest_drawn_rows(page: &str, wanted: usize) -> String {
    let rows = drawn_rows(page);
    rows[rows.len().saturating_sub(wanted)..].join("\n")
}

/// The rows of a page up to the last one anything was drawn on. Rows below it
/// carry only the attributes the renderer resets each row with, and standing in
/// for output that a caller asked to see is the one thing they must not do.
fn drawn_rows(page: &str) -> Vec<&str> {
    let mut rows: Vec<&str> = page.lines().collect();
    while rows.last().is_some_and(|row| !row_has_content(row)) {
        rows.pop();
    }
    rows
}

/// Whether a rendered row shows anything, looking past the escape sequences
/// that carry its colours rather than counting them as content.
fn row_has_content(row: &str) -> bool {
    let bytes = row.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            0x1b => index = escape_end(bytes, index),
            byte if byte < 0x20 || byte == 0x7f || byte == b' ' => index += 1,
            _ => return true,
        }
    }
    false
}

/// Where the escape sequence starting at `start` ends, so a scan can step over
/// it without mistaking its parameters for text.
fn escape_end(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    match bytes.get(index) {
        Some(b'[') => {
            index += 1;
            while bytes
                .get(index)
                .is_some_and(|byte| (0x20..0x40).contains(byte))
            {
                index += 1;
            }
            index + 1
        }
        // A string sequence runs until BEL or ST rather than a final byte.
        Some(b']' | b'P' | b'X' | b'^' | b'_') => {
            index += 1;
            while index < bytes.len() {
                match bytes[index] {
                    0x07 => return index + 1,
                    0x1b if bytes.get(index + 1) == Some(&b'\\') => return index + 2,
                    _ => index += 1,
                }
            }
            index
        }
        _ => index + 1,
    }
}

fn validate_session_id(session_id: &str) -> Result<()> {
    if is_managed_session_id(session_id) {
        Ok(())
    } else {
        bail!("refusing invalid Muxloom session id")
    }
}

pub(crate) fn is_managed_session_id(session_id: &str) -> bool {
    (session_id.starts_with(SESSION_PREFIX)
        || session_id.starts_with(LEGACY_SESSION_PREFIX)
        || is_daemon_session_id(session_id))
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

pub(crate) fn is_temporary_session_id(session_id: &str) -> bool {
    session_id.starts_with("muxloomd-temporal-") || session_id.starts_with("muxloom-temporal-")
}

pub fn is_daemon_session_id(session_id: &str) -> bool {
    session_id.starts_with(DAEMON_SESSION_PREFIX)
}

pub fn shell_join(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| shell_quote(value))
        .collect::<Vec<_>>()
        .join(" ")
}

/// One tmux command, started in a locale that keeps the tabs its formats ask
/// for.
///
/// tmux only treats a format's output as UTF-8 when the locale it starts in
/// says so, and otherwise replaces every tab with `_`. A remote `sh -lc` has no
/// locale at all unless sshd passes one through, and `LC_ALL=C` is common on
/// servers: either way the tab-separated listings collapsed into one field, so
/// tmux sessions went missing from the machine and their panes always read as
/// idle. The empty `LC_ALL` keeps an inherited one from overriding the setting,
/// and both assignments are scoped to this one command.
fn tmux_in_utf8(arguments: &[&str]) -> String {
    let mut values = vec!["LC_ALL=", "LC_CTYPE=C.UTF-8"];
    values.extend_from_slice(arguments);
    shell_join(&values)
}

/// Whole seconds since the epoch, for naming the copy a placement keeps.
fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

pub fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

struct ProfileSwitchPlan<'a> {
    move_root: bool,
    descendants: Vec<&'a crate::daemon_protocol::DaemonSession>,
}

/// Plan a profile switch for `session_id` into `target_profile`:
/// - Refuses switching any subagent (`parent.is_some()`) independently.
/// - Collects every live Agy descendant in topological parent-before-child
///   order (walking through non-Agy intermediaries as well) that is not
///   already running in `target_profile`.
/// - Skips moving `root` itself if it is already in `target_profile`, so a
///   partially-migrated fleet still brings any straggler subagents along.
fn plan_profile_switch<'a>(
    sessions: &'a [crate::daemon_protocol::DaemonSession],
    session_id: &str,
    target_profile: Option<&str>,
) -> Result<ProfileSwitchPlan<'a>> {
    let target_norm = crate::profiles::normalize(target_profile);
    let root_record = sessions.iter().find(|s| s.id == session_id);
    if let Some(root) = root_record
        && root.parent.is_some()
    {
        let ancestor = root_ancestor_label(sessions, root);
        let self_name = if root.label.trim().is_empty() {
            root.id.as_str()
        } else {
            root.label.as_str()
        };
        bail!(
            "cannot switch subagent '{self_name}' independently — switch its main agent \
             '{ancestor}' instead so all subagents move together"
        );
    }
    let move_root = root_record
        .is_none_or(|root| crate::profiles::normalize(root.profile.as_deref()) != target_norm);
    let descendants = live_agy_descendants(sessions, session_id)
        .into_iter()
        .filter(|child| crate::profiles::normalize(child.profile.as_deref()) != target_norm)
        .collect();
    Ok(ProfileSwitchPlan {
        move_root,
        descendants,
    })
}

fn live_agy_descendants<'a>(
    sessions: &'a [crate::daemon_protocol::DaemonSession],
    root_id: &str,
) -> Vec<&'a crate::daemon_protocol::DaemonSession> {
    let mut visited = std::collections::HashSet::new();
    visited.insert(root_id.to_string());
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root_id.to_string());
    let mut out = Vec::new();
    while let Some(parent_id) = queue.pop_front() {
        for session in sessions {
            if session.parent.as_deref() == Some(parent_id.as_str())
                && visited.insert(session.id.clone())
            {
                if !session.dead
                    && !session.archived
                    && session.kind.parse::<AgentKind>() == Ok(AgentKind::Agy)
                {
                    out.push(session);
                }
                queue.push_back(session.id.clone());
            }
        }
    }
    out
}

fn root_ancestor_label(
    sessions: &[crate::daemon_protocol::DaemonSession],
    session: &crate::daemon_protocol::DaemonSession,
) -> String {
    let mut current = session;
    let mut seen = std::collections::HashSet::new();
    seen.insert(current.id.as_str());
    while let Some(parent_id) = current.parent.as_deref() {
        let Some(parent) = sessions.iter().find(|s| s.id == parent_id) else {
            return parent_id.to_string();
        };
        if !seen.insert(parent.id.as_str()) {
            break;
        }
        current = parent;
    }
    if !current.label.trim().is_empty() {
        current.label.clone()
    } else {
        current.id.clone()
    }
}

/// Walk `resumed_to` links to see whether a stopped record already has a live
/// successor down the chain (bounded and cycle-guarded).
fn live_resumed_successor_id<'a>(
    sessions: &'a [DaemonSession],
    record: &'a DaemonSession,
) -> Option<&'a str> {
    let mut visited = HashSet::new();
    visited.insert(record.id.as_str());
    let mut current = record.resumed_to.as_deref();
    for _ in 0..16 {
        let next_id = current?;
        if !visited.insert(next_id) {
            return None;
        }
        let next = sessions.iter().find(|session| session.id == next_id)?;
        if !next.dead && !next.archived {
            return Some(next.id.as_str());
        }
        current = next.resumed_to.as_deref();
    }
    None
}

/// Plan which archived/dead subagents descending from `root_id` should be
/// revived alongside it, in parent-before-child BFS order.
///
/// - Skips live sessions, temporary scratch chats, plain terminals, unknown
///   kinds, superseded stopped aliases (whose `resumed_to` names another record
///   in `sessions`), and records with a live `resumed_to` successor.
/// - Still traverses through live, terminal, or superseded intermediaries so
///   stopped grandchildren hanging off them are discovered.
/// - Deterministic `(created_at, id)` sibling ordering, cycle-guarded, capped
///   at depth [`SUBAGENT_RESUME_MAX_DEPTH`] and total [`SUBAGENT_RESUME_MAX_SESSIONS`].
pub(crate) fn plan_subagent_resumes<'a>(
    sessions: &'a [DaemonSession],
    root_id: &str,
) -> Vec<&'a DaemonSession> {
    let listed: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    let superseded: HashSet<&str> = sessions
        .iter()
        .filter(|s| s.dead || s.archived)
        .filter(|s| {
            s.resumed_to
                .as_deref()
                .is_some_and(|succ| succ != s.id && listed.contains(succ))
        })
        .map(|s| s.id.as_str())
        .collect();

    let mut out = Vec::new();
    let mut visited: HashSet<&str> = [root_id].into_iter().collect();
    let mut frontier: Vec<&str> = vec![root_id];
    let mut depth = 0usize;

    while !frontier.is_empty()
        && depth < SUBAGENT_RESUME_MAX_DEPTH
        && out.len() < SUBAGENT_RESUME_MAX_SESSIONS
    {
        depth += 1;
        let mut level: Vec<&DaemonSession> = sessions
            .iter()
            .filter(|child| {
                child
                    .parent
                    .as_deref()
                    .is_some_and(|parent| frontier.contains(&parent))
                    && !visited.contains(child.id.as_str())
            })
            .collect();
        level.sort_by_key(|child| (child.created_at, child.id.as_str()));

        let mut next: Vec<&str> = Vec::new();
        for child in level {
            visited.insert(child.id.as_str());
            next.push(child.id.as_str());

            let resumable = !child.temporary
                && (child.dead || child.archived)
                && !superseded.contains(child.id.as_str())
                && live_resumed_successor_id(sessions, child).is_none()
                && child
                    .kind
                    .parse::<AgentKind>()
                    .is_ok_and(|kind| kind != AgentKind::Terminal);
            if resumable {
                out.push(child);
                if out.len() >= SUBAGENT_RESUME_MAX_SESSIONS {
                    break;
                }
            }
        }
        frontier = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(id: &str, resumed_to: Option<&str>) -> DaemonSession {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "kind": "claude",
            "path": "/work",
            "label": "",
            "created_at": 1,
            "pid": null,
            "dead": true,
            "archived": true,
            "recap": null,
            "working": false,
            "needs_attention": false,
            "attention_reason": null,
            "resumed_to": resumed_to,
        }))
        .unwrap()
    }

    #[test]
    fn a_record_whose_conversation_moved_to_a_listed_record_is_not_listed_twice() {
        let listed = without_superseded(vec![
            stored("muxloomd-claude-1-1-0", Some("muxloomd-claude-2-1-0")),
            stored("muxloomd-claude-2-1-0", None),
            // Moved to a record this machine no longer has: the only entry
            // left for that conversation, so it stays.
            stored("muxloomd-claude-3-1-0", Some("muxloomd-claude-gone")),
            stored("muxloomd-claude-4-1-0", None),
        ]);
        let ids: Vec<&str> = listed.iter().map(|session| session.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "muxloomd-claude-2-1-0",
                "muxloomd-claude-3-1-0",
                "muxloomd-claude-4-1-0"
            ]
        );

        // Revived in place after its successor stopped: running again, and
        // never folded into the stopped record it was once resumed as.
        let mut revived = stored("muxloomd-claude-1-1-0", Some("muxloomd-claude-2-1-0"));
        revived.dead = false;
        revived.archived = false;
        let listed = without_superseded(vec![revived, stored("muxloomd-claude-2-1-0", None)]);
        assert_eq!(listed.len(), 2, "{listed:?}");
    }

    #[test]
    fn quotes_shell_values() {
        assert_eq!(shell_quote("hello"), "hello");
        assert_eq!(shell_quote("two words"), "'two words'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn parses_structured_file_listings_and_previews() {
        let listing = b"/work/project\x00f\x005\x00170\x00z.txt\x00d\x000\x000\x00src\x00f\x0012\x001730000000\x00a.md\x00";
        let listing = parse_file_listing(listing).unwrap();
        assert_eq!(listing.path, "/work/project");
        assert_eq!(listing.entries.len(), 3);
        assert_eq!(listing.entries[0].name, "src");
        assert_eq!(listing.entries[1].name, "a.md");
        assert_eq!(listing.entries[1].size, 12);
        assert_eq!(listing.entries[1].mtime, 1_730_000_000);
        assert_eq!(listing.entries[1].path, "/work/project/a.md");

        let preview = parse_file_preview(
            b"/work/project/a.md\x00text/markdown\x00markdown\x0012\x000\x00# Heading\n- item\n",
        )
        .unwrap();
        assert_eq!(preview.kind, FilePreviewKind::Markdown);
        assert_eq!(preview.mime, "text/markdown");
        assert!(preview.content.contains("Heading"));
        assert!(!preview.truncated);
    }

    /// A watch reads the end of a file; the browser's preview still reads the
    /// start. Both must be true at once for the same file, or a refresh would
    /// replace a large log's tail with its head on screen.
    #[test]
    fn a_tail_preview_reads_the_end_while_the_browser_preview_starts_at_the_top() {
        // A test build never opens the machine's own companion: point the
        // bridge at a path that cannot exist so the local shell fallback
        // answers, the way a target without the bridge does.
        let config = Config {
            companion_command: "/nonexistent/muxloomd-watch-tail-test".into(),
            ..Config::default()
        };
        let runtime = Runtime::new(&config);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "muxloom-tail-preview-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("notes.log");
        let content = format!(
            "start-of-file\n{}end-of-file-marker\n",
            "padding line\n".repeat(1024)
        );
        fs::write(&path, &content).unwrap();
        let path = path.to_string_lossy().into_owned();
        let target = Target::local();

        let tail = runtime.preview_file_tail(&target, &path, 128).unwrap();
        assert_eq!(tail.size, content.len() as u64);
        assert!(
            tail.starts_mid_file,
            "a window read past the start of the file must say so"
        );
        assert!(
            !tail.truncated,
            "a tail shows the file's end; nothing was left behind after it"
        );
        assert!(
            tail.content.ends_with("end-of-file-marker\n"),
            "the newest bytes must be what the watch sees: {:?}",
            tail.content
        );
        assert!(
            !tail.content.contains("start-of-file"),
            "the head must not be pulled along with the tail"
        );
        assert_eq!(
            tail.content.len(),
            128,
            "the transfer is bounded by the window, not the file"
        );

        // A file that fits the window is shown whole, exactly as before.
        let whole = runtime
            .preview_file_tail(&target, &path, content.len() as u64)
            .unwrap();
        assert!(!whole.starts_mid_file);
        assert!(!whole.truncated);
        assert_eq!(whole.content, content);

        // The browser's preview of the very same path still begins at byte 0
        // and says so, so the two views stay separate on one target.
        let head = runtime.preview_file(&target, &path).unwrap();
        assert!(
            head.content.starts_with("start-of-file\n"),
            "a browser preview must still start at the top: {:?}",
            head.content.chars().take(40).collect::<String>()
        );
        assert!(!head.starts_mid_file);
        assert!(!head.truncated);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn maps_release_platforms_and_checks_checksum_manifests() {
        let linux = TargetPlatform {
            os: "linux".into(),
            arch: "x86_64".into(),
            musl: false,
        };
        assert_eq!(linux.claude_name().unwrap(), "linux-x64");
        assert_eq!(linux.codex_name().unwrap(), "x86_64-unknown-linux-musl");
        assert_eq!(linux.pi_name().unwrap(), "linux-x64");
        assert_eq!(linux.opencode_name().unwrap(), "linux-x64");
        let alpine = TargetPlatform {
            musl: true,
            ..linux
        };
        assert_eq!(alpine.claude_name().unwrap(), "linux-x64-musl");
        // OpenCode publishes a musl build; Pi does not, and saying so is what
        // sends that machine to Pi's own installer instead of a broken binary.
        assert_eq!(alpine.opencode_name().unwrap(), "linux-x64-musl");
        assert!(alpine.pi_name().is_err());
        let mac = TargetPlatform {
            os: "darwin".into(),
            arch: "aarch64".into(),
            musl: false,
        };
        assert_eq!(mac.pi_name().unwrap(), "darwin-arm64");
        assert_eq!(mac.opencode_name().unwrap(), "darwin-arm64");
        let manifest = concat!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  other.tar.gz\n",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  codex-package.tar.gz\n",
        );
        assert_eq!(
            checksum_for_asset(manifest, "codex-package.tar.gz").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn reads_the_digest_a_registry_publishes_for_its_own_tarball() {
        // The registry writes the digest in base64; the target checks it in
        // hex. Same number, and these are the published digests of "muxloom".
        assert_eq!(
            digest_from_integrity(
                "sha512-TNC3gdHJwIJiBN5a8CSFmJ1/aEuMnAs0GdFmGS1vjPqIfO6iqanZZemll91BQ6UZ9m8J/VzGkQjO0A74uQGHbQ=="
            )
            .unwrap(),
            (
                "4cd0b781d1c9c0826204de5af02485989d7f684b8c9c0b3419d166192d6f8cfa\
                 887ceea2a9a9d965e9a597dd4143a519f66f09fd5cc69108ced00ef8b901876d"
                    .to_string(),
                DigestAlgorithm::Sha512,
            )
        );
        // Which algorithm is the registry's call, not ours: the target has to
        // be told to check the same one.
        assert_eq!(
            digest_from_integrity("sha256-n7nOfVn7bhgESGJsuK4hJsE9qrDyKDmiucQ9A7sMgI4=")
                .unwrap()
                .1,
            DigestAlgorithm::Sha256
        );
        for rejected in [
            "",
            "sha512",
            "md5-n7nOfVn7bhgESGJsuK4hJsE9qrDyKDmiucQ9A7sMgI4=",
            // Right alphabet, wrong width: a digest that is not 512 bits long
            "sha512-n7nOfVn7bhgESGJsuK4hJsE9qrDyKDmiucQ9A7sMgI4=",
            // Not the alphabet at all.
            "sha512-****fVn7bhgESGJsuK4hJsE9qrDyKDmiucQ9A7sMgI4=",
        ] {
            assert!(
                digest_from_integrity(rejected).is_err(),
                "accepted {rejected}"
            );
        }

        // A manifest says what to fetch, not where from.
        let manifest = serde_json::json!({
            "dist": {
                "tarball": format!("{NPM_REGISTRY}/opencode-linux-x64/-/opencode-linux-x64-1.0.0.tgz"),
                "integrity": "sha256-n7nOfVn7bhgESGJsuK4hJsE9qrDyKDmiucQ9A7sMgI4=",
            }
        });
        let (url, digest, algorithm) = registry_distribution(&manifest).unwrap();
        assert!(url.starts_with(NPM_REGISTRY));
        assert_eq!(
            digest,
            "9fb9ce7d59fb6e180448626cb8ae2126c13daab0f22839a2b9c43d03bb0c808e"
        );
        assert_eq!(algorithm, DigestAlgorithm::Sha256);
        let elsewhere = serde_json::json!({
            "dist": {
                "tarball": "https://example.invalid/opencode-linux-x64-1.0.0.tgz",
                "integrity": "sha256-n7nOfVn7bhgESGJsuK4hJsE9qrDyKDmiucQ9A7sMgI4=",
            }
        });
        assert!(
            registry_distribution(&elsewhere)
                .unwrap_err()
                .to_string()
                .contains("somewhere other than the registry")
        );
    }

    #[test]
    fn a_shipped_package_is_unpacked_where_a_fetched_one_would_have_been() {
        let pulled = remote_pull_script(
            AgentKind::Pi,
            &RemoteRelease {
                version: "0.84.3".into(),
                platform_name: "linux-x64".into(),
                asset: "pi-linux-x64.tar.gz".into(),
                url: "https://example.invalid/pi-linux-x64.tar.gz".into(),
                digest: "ef".repeat(32),
                algorithm: DigestAlgorithm::Sha256,
            },
            "",
        );
        let shipped = remote_unpack_script(AgentKind::Pi, "/tmp/staging/pi.package", "0.84.3");
        // However the payload got there, what happens to it afterwards is the
        // same text, so a runtime lands in the same place either way.
        let installing = remote_install_snippet(AgentKind::Pi);
        assert!(pulled.ends_with(&installing));
        assert!(shipped.ends_with(&installing));
        assert!(shipped.contains("payload=/tmp/staging/pi.package\n"));
        assert!(shipped.contains("version=0.84.3\n"));
    }

    #[test]
    fn a_target_pulls_its_own_runtime_into_the_directories_an_upload_would_use() {
        let claude = RemoteRelease {
            version: "1.2.3".into(),
            platform_name: "linux-x64".into(),
            asset: "claude".into(),
            url: "https://example.invalid/1.2.3/linux-x64/claude".into(),
            digest: "ab".repeat(32),
            algorithm: DigestAlgorithm::Sha256,
        };
        let script = remote_pull_script(AgentKind::Claude, &claude, "export HTTPS_PROXY='p';");
        // The proxy the operator configured for this host is what the target
        // reaches the release through, so it has to be exported first.
        assert!(script.starts_with("export HTTPS_PROXY='p';\n"));
        assert!(script.contains("url=https://example.invalid/1.2.3/linux-x64/claude\n"));
        assert!(script.contains(&format!("sum={}\n", "ab".repeat(32))));
        // Bounded twice: connecting, and stalling mid-transfer.
        assert!(script.contains("--connect-timeout 8"));
        assert!(script.contains("--speed-limit 4096 --speed-time 20"));
        // Nothing is moved into place until the payload hashes to what the
        // controller resolved.
        let verified = script.find("checksum mismatch").unwrap();
        let installed = script.find(r#"mv -f "$payload" "$HOME/.local/bin/claude""#);
        assert!(installed.is_some_and(|installed| installed > verified));

        let codex = RemoteRelease {
            version: "0.9.0".into(),
            platform_name: "aarch64-apple-darwin".into(),
            asset: "codex-package-aarch64-apple-darwin.tar.gz".into(),
            url: "https://example.invalid/codex-package-aarch64-apple-darwin.tar.gz".into(),
            digest: "cd".repeat(32),
            algorithm: DigestAlgorithm::Sha256,
        };
        let script = remote_pull_script(AgentKind::Codex, &codex, "");
        assert!(script.contains(r#"tar -xzf "$payload" -C "$stage""#));
        assert!(
            script.contains(r#"ln -sfn "$releases/$version/bin/codex" "$HOME/.local/bin/codex""#)
        );

        // Pi keeps its themes and modules beside the executable, so the link
        // has to point into the release rather than at a copied-out file.
        let pi = RemoteRelease {
            version: "0.84.3".into(),
            platform_name: "linux-x64".into(),
            asset: "pi-linux-x64.tar.gz".into(),
            url: "https://example.invalid/pi-linux-x64.tar.gz".into(),
            digest: "ef".repeat(32),
            algorithm: DigestAlgorithm::Sha256,
        };
        let script = remote_pull_script(AgentKind::Pi, &pi, "");
        assert!(script.contains(r#"ln -sfn "$releases/$version/pi/pi" "$HOME/.local/bin/pi""#));

        // OpenCode's package is verified against the digest npm publishes for
        // it, which is a SHA-512, so the target has to check that one.
        let opencode = RemoteRelease {
            version: "0.5.0".into(),
            platform_name: "linux-x64".into(),
            asset: "opencode-linux-x64-0.5.0.tgz".into(),
            url: "https://example.invalid/opencode-linux-x64-0.5.0.tgz".into(),
            digest: "12".repeat(64),
            algorithm: DigestAlgorithm::Sha512,
        };
        let script = remote_pull_script(AgentKind::OpenCode, &opencode, "");
        assert!(script.contains("sha512sum"));
        assert!(script.contains("shasum -a 512"));
        assert!(script.contains(&format!("sum={}\n", "12".repeat(64))));
        assert!(
            script.contains(r#"mv -f "$stage/package/bin/opencode" "$HOME/.local/bin/opencode""#)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_pull_script_verifies_before_it_installs_and_installs_what_it_verified() {
        let has_curl = Command::new("sh")
            .args(["-c", "command -v curl >/dev/null 2>&1"])
            .status()
            .is_ok_and(|status| status.success());
        if !has_curl {
            return;
        }
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("muxloom-pull-{}-{nonce}", std::process::id()));
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let exports = format!("export HOME={};", shell_quote(&home.to_string_lossy()));

        let binary = root.join("claude-release");
        fs::write(&binary, b"claude-binary").unwrap();
        let claude = RemoteRelease {
            version: "1.2.3".into(),
            platform_name: "linux-x64".into(),
            asset: "claude".into(),
            url: format!("file://{}", binary.display()),
            digest: digest_file(&binary, DigestAlgorithm::Sha256).unwrap(),
            algorithm: DigestAlgorithm::Sha256,
        };

        // A digest that does not match what lands is the one thing that must
        // never leave a runtime behind.
        let tampered = RemoteRelease {
            digest: "ab".repeat(32),
            ..claude.clone()
        };
        let status = Command::new("sh")
            .arg("-c")
            .arg(remote_pull_script(AgentKind::Claude, &tampered, &exports))
            .output()
            .unwrap();
        assert!(!status.status.success());
        assert!(
            String::from_utf8_lossy(&status.stderr).contains("checksum mismatch"),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert!(!home.join(".local/bin/claude").exists());

        let output = Command::new("sh")
            .arg("-c")
            .arg(remote_pull_script(AgentKind::Claude, &claude, &exports))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let installed = home.join(".local/bin/claude");
        assert_eq!(fs::read(&installed).unwrap(), b"claude-binary");

        let package_root = root.join("package");
        fs::create_dir_all(package_root.join("bin")).unwrap();
        fs::write(package_root.join("bin/codex"), b"codex-binary").unwrap();
        let archive = root.join("codex-package.tar.gz");
        let packed = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&package_root)
            .arg("bin")
            .status()
            .unwrap();
        assert!(packed.success());
        let codex = RemoteRelease {
            version: "0.9.0".into(),
            platform_name: "aarch64-apple-darwin".into(),
            asset: "codex-package.tar.gz".into(),
            url: format!("file://{}", archive.display()),
            digest: digest_file(&archive, DigestAlgorithm::Sha256).unwrap(),
            algorithm: DigestAlgorithm::Sha256,
        };
        let output = Command::new("sh")
            .arg("-c")
            .arg(remote_pull_script(AgentKind::Codex, &codex, &exports))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let linked = home.join(".local/bin/codex");
        assert_eq!(fs::read(&linked).unwrap(), b"codex-binary");
        assert_eq!(
            fs::read_link(&linked).unwrap(),
            home.join(".local/share/muxloom/codex/releases/0.9.0/bin/codex")
        );

        // Pi's executable is no use without the files its publisher put beside
        // it, so the whole release stays together and the link points into it.
        let pi_root = root.join("pi-package");
        fs::create_dir_all(pi_root.join("pi/theme")).unwrap();
        fs::write(pi_root.join("pi/pi"), b"pi-binary").unwrap();
        fs::write(pi_root.join("pi/theme/dark.json"), b"{}").unwrap();
        let pi_archive = root.join("pi-linux-x64.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&pi_archive)
                .arg("-C")
                .arg(&pi_root)
                .arg("pi")
                .status()
                .unwrap()
                .success()
        );
        let pi = RemoteRelease {
            version: "0.84.3".into(),
            platform_name: "linux-x64".into(),
            asset: "pi-linux-x64.tar.gz".into(),
            url: format!("file://{}", pi_archive.display()),
            digest: digest_file(&pi_archive, DigestAlgorithm::Sha256).unwrap(),
            algorithm: DigestAlgorithm::Sha256,
        };
        let output = Command::new("sh")
            .arg("-c")
            .arg(remote_pull_script(AgentKind::Pi, &pi, &exports))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(home.join(".local/bin/pi")).unwrap(), b"pi-binary");
        assert!(
            home.join(".local/share/muxloom/pi/releases/0.84.3/pi/theme/dark.json")
                .is_file()
        );

        // OpenCode is verified against the SHA-512 npm publishes for the very
        // bytes it serves, so the target has to reach for the other tool.
        let opencode_root = root.join("opencode-package");
        fs::create_dir_all(opencode_root.join("package/bin")).unwrap();
        fs::write(
            opencode_root.join("package/bin/opencode"),
            b"opencode-binary",
        )
        .unwrap();
        let opencode_archive = root.join("opencode.tgz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&opencode_archive)
                .arg("-C")
                .arg(&opencode_root)
                .arg("package")
                .status()
                .unwrap()
                .success()
        );
        let opencode = RemoteRelease {
            version: "0.5.0".into(),
            platform_name: "linux-x64".into(),
            asset: "opencode-linux-x64-0.5.0.tgz".into(),
            url: format!("file://{}", opencode_archive.display()),
            digest: digest_file(&opencode_archive, DigestAlgorithm::Sha512).unwrap(),
            algorithm: DigestAlgorithm::Sha512,
        };
        let output = Command::new("sh")
            .arg("-c")
            .arg(remote_pull_script(AgentKind::OpenCode, &opencode, &exports))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(home.join(".local/bin/opencode")).unwrap(),
            b"opencode-binary"
        );

        // Nothing is left in the staging directory the payload passed through.
        assert!(
            fs::read_dir(home.join(".cache/muxloom/install"))
                .unwrap()
                .next()
                .is_none()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(feature = "controller")]
    #[test]
    fn installs_downloaded_agent_packages_without_system_tools() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "muxloom-local-install-{}-{nonce}",
            std::process::id()
        ));
        let home = root.join("home");
        fs::create_dir_all(&root).unwrap();

        let claude = root.join("claude");
        fs::write(&claude, b"claude-binary").unwrap();
        install_local_runtime_binary_at(&claude, "claude", &home).unwrap();
        assert_eq!(
            fs::read(home.join(".local/bin/claude")).unwrap(),
            b"claude-binary"
        );

        let archive = root.join("codex.tar.gz");
        let encoder = flate2::write::GzEncoder::new(
            File::create(&archive).unwrap(),
            flate2::Compression::default(),
        );
        let mut package = tar::Builder::new(encoder);
        let payload = b"codex-binary";
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        package
            .append_data(&mut header, "bin/codex", &payload[..])
            .unwrap();
        package.into_inner().unwrap().finish().unwrap();

        let extracted = extract_cached_bundle_executable(&archive, AgentKind::Codex).unwrap();
        assert_eq!(fs::read(extracted).unwrap(), b"codex-binary");
        #[cfg(unix)]
        {
            install_local_bundle_at(&archive, AgentKind::Codex, "1.2.3", &home).unwrap();
            assert_eq!(
                fs::read(home.join(".local/bin/codex")).unwrap(),
                b"codex-binary"
            );
            assert!(
                home.join(".local/share/muxloom/codex/releases/1.2.3/bin/codex")
                    .is_file()
            );
        }
        #[cfg(not(unix))]
        {
            let error =
                install_local_bundle_at(&archive, AgentKind::Codex, "1.2.3", &home).unwrap_err();
            assert!(error.to_string().contains("unsupported on this platform"));
            assert!(
                !home
                    .join(".local/share/muxloom/codex/releases/1.2.3")
                    .exists()
            );
        }

        // The same unpacking serves every runtime that ships a directory: only
        // where its executable sits inside the package differs.
        let pi_archive = root.join("pi.tar.gz");
        let encoder = flate2::write::GzEncoder::new(
            File::create(&pi_archive).unwrap(),
            flate2::Compression::default(),
        );
        let mut package = tar::Builder::new(encoder);
        for (name, payload) in [
            ("pi/pi", &b"pi-binary"[..]),
            ("pi/theme/dark.json", &b"{}"[..]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            package.append_data(&mut header, name, payload).unwrap();
        }
        package.into_inner().unwrap().finish().unwrap();
        #[cfg(unix)]
        {
            install_local_bundle_at(&pi_archive, AgentKind::Pi, "0.84.3", &home).unwrap();
            assert_eq!(fs::read(home.join(".local/bin/pi")).unwrap(), b"pi-binary");
            assert!(
                home.join(".local/share/muxloom/pi/releases/0.84.3/pi/theme/dark.json")
                    .is_file()
            );
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tunnel_control_paths_are_stable_and_config_specific() {
        let first = tunnel_control_path("18118:127.0.0.1:8118");
        assert_eq!(first, tunnel_control_path("18118:127.0.0.1:8118"));
        assert_ne!(first, tunnel_control_path("28118:127.0.0.1:8118"));
        assert!(first.ends_with("-%C"));
    }

    #[test]
    fn controller_downloads_translate_remote_loopback_proxy_through_tunnel() {
        let config = Config {
            reverse_tunnel: "18118:127.0.0.1:8118".into(),
            ..Config::default()
        };
        let runtime = Runtime::new(&config);
        let environment = vec![
            ("HTTPS_PROXY".into(), "http://127.0.0.1:18118".into()),
            ("NO_PROXY".into(), "localhost".into()),
        ];
        assert_eq!(
            runtime.controller_download_environment(&Target::ssh("gpu"), &environment),
            [
                ("HTTPS_PROXY".into(), "http://127.0.0.1:8118".into()),
                ("NO_PROXY".into(), "localhost".into()),
            ]
        );
    }

    #[test]
    fn a_local_install_takes_the_controller_download_route() {
        // Codex and Claude ship no fallback install command, so the controller
        // download is the only way either of them is ever installed - on this
        // machine as much as on a remote. Gating that route on the target being
        // remote left a local "Install Claude" falling straight through to the
        // empty command and reporting that none was configured, having tried
        // nothing at all.
        //
        // A dead proxy stands in for the release server, so the test resolves
        // nothing and reaches the network no further than a refused connection
        // to a closed port. What is being asserted is which route the install
        // took, and the error naming the download is what proves a local target
        // now reaches it. Nothing is written: the failure lands in release
        // resolution, before any cache path is even built.
        let runtime = Runtime::new(&Config::default());
        let command = CommandConfig {
            command: "claude".into(),
            args: Vec::new(),
            install: String::new(),
            sync_files: Vec::new(),
        };
        let environment = vec![("HTTPS_PROXY".into(), "http://127.0.0.1:1".into())];
        let error = runtime
            .install_runtime_with_progress(
                &Target::local(),
                AgentKind::Claude,
                &command,
                &environment,
                false,
                |_| {},
            )
            .expect_err("a dead proxy resolves no release");
        let error = format!("{error:#}");
        assert!(
            error.contains("every built-in install failed"),
            "a local install must report the download it attempted: {error}"
        );
        assert!(
            !error.contains("no install command is configured"),
            "and must not fall through to an install command it never needed: {error}"
        );
    }

    #[test]
    fn parses_probe_and_sessions() {
        let output = concat!(
            "tmux=1\n",
            "codex=1\n",
            "claude=0\n",
            "pi=1\n",
            "opencode=0\n",
            "muxloom-codex-10-2\tcodex\t/work/a b\talpha\t10\t\t\t\t\t0\t123\n",
            "ad-claude-11-2\t\t\t\t\tclaude\t/work/remote\tdone\t11\t1\t456\n"
        );
        let (probe, sessions) = parse_discovery("gpu", output).unwrap();
        assert!(
            probe.tmux
                && probe.has(AgentKind::Codex)
                && !probe.has(AgentKind::Claude)
                && probe.has(AgentKind::Pi)
        );
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].path, "/work/a b");
        assert!(sessions[0].id.starts_with("muxloom-"));
        assert_eq!(sessions[0].target_id, "gpu");
        assert!(sessions[1].id.starts_with("ad-"));
        assert!(sessions[1].dead, "remote dead panes must be archived");
    }

    /// tmux replaces the tabs a format asks for with `_` when it starts in a
    /// locale that does not name UTF-8 — and a remote `sh -lc` often has no
    /// locale at all. Every listing parsed below is tab-separated, so the
    /// command has to carry the locale that keeps them.
    #[test]
    fn a_tmux_listing_is_asked_for_in_a_utf8_locale() {
        assert_eq!(
            tmux_in_utf8(&["tmux", "list-panes", "-F", "#{session_name}\t#{pane_dead}"]),
            "LC_ALL= LC_CTYPE=C.UTF-8 tmux list-panes -F '#{session_name}\t#{pane_dead}'"
        );
    }

    /// A machine that gains a daemon does not lose the agents tmux was already
    /// holding, and the listing is the only thing that can say so. Left out of
    /// it they run on with no row to press `x` on - which is how three claude
    /// sessions a chat channel had launched were still running two days after
    /// the person thought they had closed them.
    #[test]
    fn a_daemon_listing_still_names_the_agents_tmux_is_holding() {
        let (_, stranded) = parse_discovery(
            "local",
            concat!(
                "muxloom-claude-100-5\tclaude\t/work\tWeChat\t100\t\t\t\t\t0\t9001\n",
                "muxloom-codex-101-6\tcodex\t/work\tover\t101\t\t\t\t\t1\t9002\n",
                "muxloom-claude-102-7\tclaude\t/work\tknown\t102\t\t\t\t\t0\t9003\n"
            ),
        )
        .expect("the pane records parse");
        let (_, mut sessions) = parse_discovery(
            "local",
            "muxloom-claude-102-7\tclaude\t/work\tknown\t102\t\t\t\t\t0\t9003\n",
        )
        .expect("the daemon listing parses");
        merge_stranded_tmux_sessions(&mut sessions, stranded);
        let ids: Vec<&str> = sessions.iter().map(|session| session.id.as_str()).collect();
        // The live one tmux is holding is the whole point of the sweep.
        assert!(ids.contains(&"muxloom-claude-100-5"), "{ids:?}");
        // A pane that has already ended is the remains of a backend this
        // machine has left, and nothing would ever clear the row.
        assert!(!ids.contains(&"muxloom-codex-101-6"), "{ids:?}");
        // And one the listing already carries is not carried twice.
        assert_eq!(
            ids.iter()
                .filter(|id| **id == "muxloom-claude-102-7")
                .count(),
            1,
            "{ids:?}"
        );
    }

    #[test]
    fn accepts_current_and_legacy_managed_session_ids() {
        assert!(is_managed_session_id("muxloom-codex-10-2"));
        assert!(is_managed_session_id("ad-claude-10-2"));
        assert!(!is_managed_session_id("other-codex-10-2"));
        assert!(!is_managed_session_id("muxloom-invalid/session"));
    }

    #[test]
    fn parses_paged_history_metadata() {
        let page =
            parse_history_page("__AD_INFO__120\t24\t80\t120\nline one\nline two\n", 999).unwrap();
        assert_eq!(page.history_size, 120);
        assert_eq!(page.pane_height, 24);
        assert_eq!(page.pane_width, 80);
        assert_eq!(page.offset_from_bottom, 120);
        assert_eq!(page.text, "line one\nline two");
        assert!(!page.has_older());
    }

    #[test]
    fn a_recap_shows_what_a_short_session_printed_rather_than_the_blank_rows_under_it() {
        // What a page of a barely-used screen looks like: one printed row, then
        // rows the renderer only resets the attributes on.
        let mut page = String::from("muxloom-smoke\u{1b}[m");
        for _ in 0..19 {
            page.push_str("\n\u{1b}[m");
        }
        assert_eq!(newest_drawn_rows(&page, 20), "muxloom-smoke\u{1b}[m");
    }

    #[test]
    fn a_recap_keeps_the_newest_rows_and_the_blank_ones_between_them() {
        let page = (0..30)
            .map(|row| {
                if row == 27 {
                    "\u{1b}[m".to_string()
                } else {
                    format!("row {row}\u{1b}[m")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            newest_drawn_rows(&page, 4),
            "row 26\u{1b}[m\n\u{1b}[m\nrow 28\u{1b}[m\nrow 29\u{1b}[m"
        );
        assert_eq!(newest_drawn_rows("\u{1b}[m\n\u{1b}[m", 20), "");
    }

    #[test]
    fn styling_and_titles_do_not_count_as_terminal_output() {
        assert!(!row_has_content("\u{1b}[m"));
        assert!(!row_has_content("\u{1b}[K\u{1b}[38;5;24m   \u{1b}[m"));
        assert!(!row_has_content("\u{1b}]0;muxloom\u{7}"));
        assert!(!row_has_content("\u{1b}]8;;https://example.com\u{1b}\\"));
        assert!(row_has_content("\u{1b}[1mdone\u{1b}[m"));
        assert!(row_has_content("\u{1b}[m你好"));
    }

    /// The words of a question are only ever read once the terminal's state
    /// says one is being asked; here they are read off dialogs as the CLIs
    /// draw them.
    #[test]
    fn a_dialog_question_is_the_prose_above_its_numbered_options() {
        let codex = concat!(
            "  $ cargo test\n",
            "› Would you like to run the following command?\n",
            "› 1. Yes\n",
            "  2. No\n",
            "  Press enter to confirm\n"
        );
        assert_eq!(
            dialog_question(codex).as_deref(),
            Some("Would you like to run the following command?")
        );
        let claude = format!(
            "{}\n Bash command\n\n   curl -sI https://example.com | head -3\n\n This command requires approval\n\n \
             Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and don’t ask again for: curl\n   4. No\n\n \
             Esc to cancel · Tab to amend\n",
            rule()
        );
        assert_eq!(
            dialog_question(&claude).as_deref(),
            Some("Do you want to proceed?")
        );
        // Nothing above the options: no words to give.
        assert_eq!(dialog_question("❯ 1. Yes\n  2. No\nEsc to cancel"), None);
        // A numbered list that scrolled up under later work is transcript.
        let mut stale =
            String::from("Would you like to run the following command?\n› 1. Yes\n  2. No\n");
        stale.push_str(
            &(0..30)
                .map(|index| format!("working output {index}\n"))
                .collect::<String>(),
        );
        assert_eq!(dialog_question(&stale), None);
        // An idle agent whose answer ended in a numbered list, over its empty
        // prompt box: no option is marked, so nothing is being asked.
        let answered = format!(
            "  3. 没有其他地方用到它：新代码里出现的 ref_selected_topk: 64 在 seedance_pf_recipe.py（PF\n  \
             用的配置），另外 seedance_bd_attn.py 只用于 BD，都和这次 480p T2VA 无关。\n\n  \
             4. 每层的 selected_topk 也一致：两边都是按全局层号取。\n\n✻ Sautéed for 2m 6s\n\n{}\n❯\n{}\n  \
             ⏵⏵ auto mode on (shift+tab to cycle)\n",
            rule(),
            rule()
        );
        assert_eq!(dialog_question(&answered), None);
        assert!(!dialog_shown(&answered));
        // Claude Code asking a question of its own: options with descriptions
        // under them, a free-text option, and one more below a rule. The last
        // numbered row is not the dialog; the marked one is.
        let asked = format!(
            "  Two calls are yours before I push:\n{}\n←  ☐ Push target  ☐ E2E test  ✔ Submit  →\n\n\
             Where should I push the commit?\n\n❯ 1. New branch + MR (recommended)\n     Push to \
             feature/alloc_conf_ordering and you open an MR.\n  2. Direct to the shared branch\n     \
             Clean, but live for every teammate at once, and\n     awkward to undo.\n  3. Type \
             something.\n{}\n  4. Chat about this\n\nEnter to select · Tab/Arrow keys to navigate · \
             Esc to cancel\n",
            rule(),
            rule()
        );
        assert!(dialog_shown(&asked));
        assert_eq!(
            dialog_question(&asked).as_deref(),
            Some("Where should I push the commit?")
        );
        // With the keyboard on a later option, the question is the same.
        let moved = asked
            .replace("❯ 1. New branch", "  1. New branch")
            .replace("  2. Direct", "❯ 2. Direct");
        assert_eq!(
            dialog_question(&moved).as_deref(),
            Some("Where should I push the commit?")
        );
        // OpenCode draws its answers as buttons on one row, not as options,
        // so its question is not read: the state still says it waits.
        let opencode = concat!(
            "  ┃  △ Permission required\n",
            "  ┃    # Shell command\n",
            "  ┃  $ curl -sI https://example.com\n",
            "  ┃   Allow once   Allow always   Reject     enter confirm\n"
        );
        assert_eq!(dialog_question(opencode), None);
    }

    /// A tmux pane's state is read the way the daemon reads a session it
    /// owns: title spinner or fresh output is a turn, a title that changed
    /// without one is a blink, a hidden cursor is a dialog.
    #[test]
    fn a_tmux_pane_is_classified_off_its_title_cursor_and_activity() {
        let sample = |title: &str, cursor: &str, activity: u64| {
            parse_pane_sample(&format!("{title}\t{cursor}\t0\t{activity}\n")).unwrap()
        };
        assert_eq!(
            sample("[ . ] Action Required | codex", "1", 1_000),
            PaneSample {
                title: "[ . ] Action Required | codex".into(),
                cursor_shown: true,
                alternate_screen: false,
                activity: 1_000,
            }
        );
        // A title holding a tab is still read: the fields are taken from the right.
        assert_eq!(parse_pane_sample("a\tb\t0\t1\t7").unwrap().title, "a\tb");
        assert_eq!(parse_pane_sample("garbage"), None);

        let now = 2_000;
        let spinning = sample("⠹ codex", "1", 1_000);
        assert_eq!(
            tmux_pane_status(AgentKind::Codex, &spinning, &spinning, now),
            Status::Working
        );
        let fresh = sample("OpenCode", "1", now - 1);
        assert_eq!(
            tmux_pane_status(AgentKind::OpenCode, &fresh, &fresh, now),
            Status::Working
        );
        let idle = sample("codex", "1", 1_000);
        assert_eq!(
            tmux_pane_status(AgentKind::Codex, &idle, &idle, now),
            Status::Idle
        );
        let blink_a = sample("[ . ] Action Required | codex", "1", 1_000);
        let blink_b = sample("[ ! ] Action Required | codex", "1", 1_000);
        assert_eq!(
            tmux_pane_status(AgentKind::Codex, &blink_a, &blink_b, now),
            Status::Waiting
        );
        let dialog = sample("✳ Claude Code", "0", 1_000);
        assert_eq!(
            tmux_pane_status(AgentKind::Claude, &dialog, &dialog, now),
            Status::Waiting
        );
        // pi never shows the terminal cursor, so hiding it says nothing.
        let pi = sample("π - pi", "0", 1_000);
        assert_eq!(tmux_pane_status(AgentKind::Pi, &pi, &pi, now), Status::Idle);
    }

    /// Claude Code's approval dialog repaints about twice a second, so the
    /// pane's last activity stays fresh for as long as the question sits
    /// there. What says it waits is the cursor the dialog hid, not the quiet
    /// the repaint never gives it.
    #[test]
    fn a_tmux_dialog_that_keeps_repainting_is_still_waiting() {
        let sample = |title: &str, cursor: &str, activity: u64| {
            parse_pane_sample(&format!("{title}\t{cursor}\t0\t{activity}\n")).unwrap()
        };
        let now = 2_000;
        let repainting = sample("✳ Claude Code", "0", now - 1);
        assert_eq!(
            tmux_pane_status(AgentKind::Claude, &repainting, &repainting, now),
            Status::Waiting
        );
    }

    /// A rule as wide as Claude Code draws one.
    fn rule() -> String {
        "─".repeat(120)
    }

    #[test]
    fn an_empty_prompt_box_is_ready_whether_or_not_a_turn_is_running() {
        // Both frames are Claude Code v2.1.233, read off a live session: idle
        // after a turn, and mid-turn with the interrupt hint up. The box is
        // drawn and empty either way, which is the whole point — a message
        // delivered during a turn is held and read when the turn ends.
        let idle = format!(
            "⏺ A\n\n✻ Baked for 6s\n\n{}\n❯\n{}\n  ⏸ manual mode on · ? for shortcuts · ← for agents\n",
            rule(),
            rule()
        );
        assert_eq!(composer(AgentKind::Claude, &idle), Some(Composer::Ready));

        let working = format!(
            "⏺ one\n  two\n\n✻ Discombobulating… (10s · thinking with xhigh effort)\n\n{}\n❯\n{}\n  \
             ⏸ manual mode on · esc to interrupt · ← for agents\n",
            rule(),
            rule()
        );
        assert_eq!(composer(AgentKind::Claude, &working), Some(Composer::Ready));
    }

    #[test]
    fn a_prompt_box_somebody_is_still_typing_in_is_occupied() {
        // What muxloom's own send_input used to leave behind: text in the box
        // and no submission. Anything pasted now joins it and goes in as one
        // message.
        let stranded = format!(
            "⏺ A\n\n{}\n❯ Reply with exactly the single word BEE and nothing else, no preamble.\n{}\n \
             ⏸ manual mode on\n",
            rule(),
            rule()
        );
        assert_eq!(
            composer(AgentKind::Claude, &stranded),
            Some(Composer::Occupied)
        );

        // Wrapped over two rows, as a long line is drawn.
        let wrapped = format!(
            "{}\n❯ Without using any tools at all, write out the numbers 1 through 120 as English \
             words,\n  one per line.\n{}\n  ⏸ manual mode on\n",
            rule(),
            rule()
        );
        assert_eq!(
            composer(AgentKind::Claude, &wrapped),
            Some(Composer::Occupied)
        );
    }

    #[test]
    fn a_dialog_leaves_no_prompt_box_to_deliver_into() {
        // Claude Code replaces the box with the question while it asks one, so
        // a paste would answer the question. Read off a live permission prompt.
        let dialog = format!(
            "⏺ Write(probe.txt)\n\n{}\n Create file\n probe.txt\n{}\n  1 hi\n{}\n Do you want to \
             create probe.txt?\n ❯ 1. Yes\n   2. Yes, allow all edits during this session \
             (shift+tab)\n   3. No\n\n Esc to cancel · Tab to amend\n",
            rule(),
            "╌".repeat(120),
            "╌".repeat(120)
        );
        assert_eq!(composer(AgentKind::Claude, &dialog), Some(Composer::Absent));
        // And the question it asks is read from the row above the options.
        assert_eq!(
            dialog_question(&dialog).as_deref(),
            Some("Do you want to create probe.txt?")
        );
    }

    #[test]
    fn a_runtime_that_is_not_on_the_pty_yet_has_no_prompt_box() {
        // A launch that ran an upgrade first: the kind says codex, the screen
        // is a package manager. Bracketed paste into this lands as literal
        // escape codes in a shell.
        let updating = "Updating Codex via `brew upgrade --cask codex`...\n==> Auto-updating \
                        Homebrew...\nYou have 61 outdated formulae and 3 outdated casks \
                        installed.\n";
        assert_eq!(composer(AgentKind::Codex, updating), Some(Composer::Absent));
        assert_eq!(
            composer(AgentKind::Claude, updating),
            Some(Composer::Absent)
        );
        // pi and OpenCode also have a composer muxloom now reads; a screen with
        // no input line at all still reads as a box that is not there.
        assert_eq!(composer(AgentKind::Pi, updating), Some(Composer::Absent));
        assert_eq!(
            composer(AgentKind::OpenCode, updating),
            Some(Composer::Absent)
        );
        // A terminal has no box to read.
        assert_eq!(composer(AgentKind::Terminal, "tiger $ "), None);
    }

    #[test]
    fn codex_reads_its_own_prompt_line() {
        // Codex v0.149.1, live: the placeholder is not something anybody typed.
        let empty = "• Reconnecting... 1/5 (4s • esc to interrupt)\n\n» Ask Codex to do \
                     anything\n\n  gpt-5.6-sol ultra · /private/tmp/muxprobe\n";
        assert_eq!(composer(AgentKind::Codex, empty), Some(Composer::Ready));

        let typed = "»  with exactly the single word BEE and nothing else. No tools, no \
                     preamble.\n\n  tab to queue message                        100% context \
                     left\n";
        assert_eq!(composer(AgentKind::Codex, typed), Some(Composer::Occupied));

        // Its trust dialog draws choices with `›`, and no composer at all.
        let trust = "  Do you trust the contents of this directory?\n\n› 1. Yes, continue\n  2. \
                     No, quit\n\n  Press enter to continue\n";
        assert_eq!(composer(AgentKind::Codex, trust), Some(Composer::Absent));
    }

    #[test]
    fn pi_reads_its_prompt_line_and_holds_back_for_dialogs() {
        // Idle with a drawn, empty prompt: a message may go in.
        let idle = concat!(
            "> what does the renderer do?\n", // a transcript row, scrolled above
            "\n",
            "❯ \n",
            "Ctrl+N new session · Enter to interrupt· ? for shortcuts\n",
        );
        assert_eq!(composer(AgentKind::Pi, idle), Some(Composer::Ready));

        // Somebody is mid-sentence in the box: a paste joins it and goes in as
        // one message nobody wrote.
        let typed = concat!(
            "❯ tell me about the parser and nothing else\n",
            "Ctrl+N new session · Enter to send\n",
        );
        assert_eq!(composer(AgentKind::Pi, typed), Some(Composer::Occupied));

        // A select dialog replaces the box, so nothing may be delivered.
        let choosing = concat!(
            "Choose a model\n",
            "  › 1. DeepSeek-V4-Flash (sglang-soil)\n",
            "    2. Butternut-V4-Pro (sglang-soil)\n",
            "\n",
            "Esc to cancel · Tab to amend\n",
        );
        assert_eq!(composer(AgentKind::Pi, choosing), Some(Composer::Absent));
    }

    #[test]
    fn opencode_reads_its_bordered_composer_box() {
        // Real idle screen (OpenCode 1.18.23): the composer is a ┃-bordered
        // box holding the greyed placeholder and a model status line above the
        // ╹▀▀▀ border. No prompt glyph is drawn — the old glyph-based reader
        // classified this as Absent and left messages queued for 60s.
        let idle = concat!(
            "                             ┃\n",
            "                             ┃  Ask anything... \"Fix a TODO in the codebase\"\n",
            "                             ┃\n",
            "                             ┃  Build · Qwen3.8-27B (SGLang via SOIL) Qwen3.8-27B (SGLang via SOIL)\n",
            "                             ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n",
            "                             tab agents  ctrl+p commands\n",
            "  ~/Works/Terminal:main  ⊙ 1 MCP /status  1.18.23\n",
        );
        assert_eq!(composer(AgentKind::OpenCode, idle), Some(Composer::Ready));

        // A running turn: the input row is empty and only the model status
        // line (with the working path) remains in the box. The ▣ activity
        // line above the box must not be mistaken for box content.
        let working = concat!(
            "     ▣  Build · Qwen3.8-27B (SGLang via SOIL) · 6.0s\n",
            "\n",
            "  ┃\n",
            "  ┃\n",
            "  ┃  Build · Qwen3.8-27B (SGLang via SOIL) Qwen3.8-27B (SGLang via SOIL)                    ~/Works/xperf_infer:zhen/layer_cut\n",
            "  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n",
            "   /Users/bytedance/Works/xperf_infer  22.4K (9%)  ctrl+p commands  • OpenCode 1.18.23\n",
        );
        assert_eq!(
            composer(AgentKind::OpenCode, working),
            Some(Composer::Absent)
        );

        // A draft typed into the box (wrapped across rows) keeps it Occupied;
        // the status line below must not be read as typed text.
        let draft = concat!(
            "  ┃\n",
            "  ┃  Debug the session recovery by reading the keeper handshake, tracing\n",
            "  ┃  how a superseded daemon releases the socket, and confirming the\n",
            "  ┃\n",
            "  ┃  Build · Qwen3.8-27B (SGLang via SOIL) Qwen3.8-27B (SGLang via SOIL)\n",
            "  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\n",
        );
        assert_eq!(
            composer(AgentKind::OpenCode, draft),
            Some(Composer::Occupied)
        );

        // A screen without the box (dialog, installer, startup) has nowhere
        // to deliver into.
        let no_box = concat!(
            "⚡ Reading sessions… (esc to interrupt)\n",
            "\n",
            "ctrl+r session · ctrl+o files\n",
        );
        assert_eq!(
            composer(AgentKind::OpenCode, no_box),
            Some(Composer::Absent)
        );
    }

    #[test]
    fn parses_rankable_history_matches() {
        let matches =
            parse_history_matches("__AD_RECAP__3\tapprove now\n__AD_HISTORY__91\tolder mention\n");
        assert_eq!(matches.len(), 2);
        assert!(matches[0].recap);
        assert_eq!(matches[1].line_number, 91);
    }

    #[test]
    fn parses_directory_entries_and_runtime_resume_metadata() {
        let listing =
            parse_directory_listing(b"/work/project\n./src\0./.hidden\0./tests\0").unwrap();
        assert_eq!(listing.path, "/work/project");
        assert_eq!(listing.directories, [".hidden", "src", "tests"]);

        let codex = concat!(
            "\u{1e}INDEX\n",
            "{\"id\":\"codex-id\",\"thread_name\":\"Fix the renderer\",\"updated_at\":\"2026-07-20T10:00:00Z\"}\n",
            "\u{1e}SESSION\n",
            "/home/test/.codex/sessions/rollout-codex-id.jsonl\n",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"codex-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T09:00:00Z\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"first codex prompt\"}}\n"
        );
        let candidates = parse_resume_candidates(AgentKind::Codex, "/work/project/", codex);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "codex-id");
        assert_eq!(candidates[0].kind, AgentKind::Codex);
        assert_eq!(
            candidates[0].source_path,
            "/home/test/.codex/sessions/rollout-codex-id.jsonl"
        );
        assert_eq!(candidates[0].recap.as_deref(), Some("Fix the renderer"));
        assert_eq!(
            candidates[0].first_message.as_deref(),
            Some("first codex prompt")
        );
        assert_eq!(
            candidates[0].last_message.as_deref(),
            Some("first codex prompt")
        );

        let claude = concat!(
            "\u{1e}SESSION\n",
            "/home/test/.claude/projects/claude-id.jsonl\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:00Z\",\"message\":{\"content\":\"first claude prompt\"}}\n"
        );
        let candidates = parse_resume_candidates(AgentKind::Claude, "/work/project", claude);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].kind, AgentKind::Claude);
        assert_eq!(candidates[0].recap, None);
        assert_eq!(
            candidates[0].first_message.as_deref(),
            Some("first claude prompt")
        );
        assert_eq!(
            candidates[0].last_message.as_deref(),
            Some("first claude prompt")
        );
        assert!(
            parse_resume_candidates(AgentKind::Claude, "/other", claude).is_empty(),
            "resume candidates must match the exact working directory"
        );
    }

    /// A Claude subagent writes its own file, under the same folder and under
    /// its parent's session id. Read as a conversation it answers to the
    /// parent's id with a subagent's words, and being written later it wins the
    /// dedup — so the parent's own history disappears behind it and the file
    /// the id points at is one nothing can be resumed from.
    #[test]
    fn a_claude_subagents_transcript_is_not_a_conversation_to_resume() {
        let sessions = concat!(
            "\u{1e}SESSION\n",
            "/home/test/.claude/projects/claude-id.jsonl\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:00Z\",\"message\":{\"content\":\"configure the sglang proxy\"}}\n",
            "\u{1e}SESSION\n",
            "/home/test/.claude/projects/claude-id/subagents/agent-1.jsonl\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-id\",\"cwd\":\"/work/project\",\"isSidechain\":true,\"timestamp\":\"2026-07-20T12:00:00Z\",\"message\":{\"content\":\"grep the tree for retry markers\"}}\n",
        );
        let candidates = parse_resume_candidates(AgentKind::Claude, "/work/project", sessions);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].source_path,
            "/home/test/.claude/projects/claude-id.jsonl"
        );
        assert_eq!(candidates[0].summary(), "configure the sglang proxy");
    }

    /// Claude Code renames a session as it goes, and the name it settled on is
    /// the one worth showing. Transcripts written by older builds name it once,
    /// under a key those builds no longer write.
    #[test]
    fn claude_resume_candidates_carry_the_latest_name_the_session_was_given() {
        let renamed = concat!(
            "\u{1e}SESSION\n",
            "/home/test/.claude/projects/claude-id.jsonl\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:00Z\",\"message\":{\"content\":\"first claude prompt\"}}\n",
            "{\"type\":\"ai-title\",\"aiTitle\":\"Reading the daemon\",\"sessionId\":\"claude-id\"}\n",
            "{\"type\":\"ai-title\",\"aiTitle\":\"Recap from the transcript\",\"sessionId\":\"claude-id\"}\n"
        );
        let candidates = parse_resume_candidates(AgentKind::Claude, "/work/project", renamed);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].recap.as_deref(),
            Some("Recap from the transcript")
        );

        let legacy = concat!(
            "\u{1e}SESSION\n",
            "/home/test/.claude/projects/old-id.jsonl\n",
            "{\"type\":\"summary\",\"summary\":\"Named by an older build\"}\n",
            "{\"type\":\"user\",\"sessionId\":\"old-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:00Z\",\"message\":{\"content\":\"first claude prompt\"}}\n"
        );
        let candidates = parse_resume_candidates(AgentKind::Claude, "/work/project", legacy);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].recap.as_deref(),
            Some("Named by an older build")
        );
    }

    /// A conversation the runtime never named is shown by what was said in it,
    /// and the runtime files a good deal under the person's own role that
    /// nobody said. A quarter of the conversations on this machine open with
    /// the caveat below; listed by their first "message" they would all be
    /// called the same thing.
    #[test]
    fn a_conversation_is_never_listed_by_the_machinery_it_opens_with() {
        let sessions = concat!(
            "\u{1e}SESSION\n",
            "/home/test/.claude/projects/claude-id.jsonl\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:00Z\",\"message\":{\"content\":\"<local-command-caveat>Caveat: The messages below were generated by the user while running local commands.</local-command-caveat>\"}}\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:01Z\",\"message\":{\"content\":\"<command-name>/model</command-name>\"}}\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:02Z\",\"message\":{\"content\":\"why is the port forward failing?\"}}\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:03Z\",\"message\":{\"content\":\"[Request interrupted by user]\"}}\n",
        );
        let candidates = parse_resume_candidates(AgentKind::Claude, "/work/project", sessions);
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].summary(),
            "why is the port forward failing?",
            "the one line anybody actually typed"
        );
        assert_eq!(
            candidates[0].last_message.as_deref(),
            Some("why is the port forward failing?"),
            "an interruption is not the last word either"
        );

        // Codex files the environment it was handed the same way.
        let codex = concat!(
            "\u{1e}SESSION\n",
            "/home/test/.codex/sessions/codex-id.jsonl\n",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"codex-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T11:00:00Z\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"<environment_context> cwd: /work/project </environment_context>\"}]}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"trace the memory peak\"}]}}\n",
        );
        let candidates = parse_resume_candidates(AgentKind::Codex, "/work/project", codex);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].summary(), "trace the memory peak");
    }

    /// pi opens a transcript with a header line that carries the id and the
    /// folder, names the conversation on a line of its own whenever the name
    /// changes, and files a tool's answer as a message under a role of its own.
    #[test]
    fn pi_resume_candidates_come_from_the_header_the_name_and_what_the_person_typed() {
        let sessions = concat!(
            "\u{1e}SESSION\n",
            "/home/test/.pi/agent/sessions/--work-project--/2026-07-20T09-00-00-000Z_pi-id.jsonl\n",
            "{\"type\":\"session\",\"version\":3,\"id\":\"pi-id\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T09:00:00.000Z\"}\n",
            "{\"type\":\"session_info\",\"name\":\"A first guess at a name\",\"timestamp\":\"2026-07-20T09:00:01.000Z\"}\n",
            "{\"type\":\"message\",\"timestamp\":\"2026-07-20T09:00:02.000Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"first pi prompt\"}]}}\n",
            "{\"type\":\"message\",\"timestamp\":\"2026-07-20T09:00:03.000Z\",\"message\":{\"role\":\"tool\",\"content\":[{\"type\":\"text\",\"text\":\"a tool answered\"}]}}\n",
            "{\"type\":\"message\",\"timestamp\":\"2026-07-20T09:00:04.000Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"second pi prompt\"}]}}\n",
            "{\"type\":\"session_info\",\"name\":\"What it is really about\",\"timestamp\":\"2026-07-20T09:00:05.000Z\"}\n",
        );

        let candidates = parse_resume_candidates(AgentKind::Pi, "/work/project", sessions);

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "pi-id");
        assert_eq!(candidates[0].kind, AgentKind::Pi);
        assert_eq!(
            candidates[0].recap.as_deref(),
            Some("What it is really about")
        );
        assert_eq!(
            candidates[0].first_message.as_deref(),
            Some("first pi prompt")
        );
        assert_eq!(
            candidates[0].last_message.as_deref(),
            Some("second pi prompt"),
            "a tool's answer is not something either party said"
        );
        assert_eq!(candidates[0].updated_at, "2026-07-20T09:00:05.000Z");
        assert!(
            parse_resume_candidates(AgentKind::Pi, "/other", sessions).is_empty(),
            "resume candidates must match the exact working directory"
        );
    }

    #[test]
    fn opencode_resume_candidates_come_from_what_opencode_says_about_itself() {
        let answer = r#"[
          {"id":"ses_here","directory":"/work/project","title":"What it is really about",
           "created":1787659401726,"updated":1787659402199,
           "first_text":"first opencode prompt","last_text":"The keeper spawn is what fails."},
          {"id":"ses_unnamed","directory":"/work/project",
           "title":"New session - 2026-08-25T12:03:21.726Z",
           "created":1787659401726,"updated":1787659402199,
           "first_text":"<system-reminder>a plan file exists</system-reminder>","last_text":null},
          {"id":"ses_elsewhere","directory":"/work/other","title":"Somewhere else entirely",
           "created":1787659401726,"updated":1787659402199,
           "first_text":null,"last_text":null}
        ]"#;
        let rows = crate::native_history::opencode_rows(answer);
        let candidates: Vec<_> = rows
            .iter()
            .filter_map(|row| parse_opencode_resume(row, "/work/project"))
            .collect();

        assert_eq!(candidates.len(), 2, "{candidates:?}");
        assert_eq!(candidates[0].id, "ses_here");
        assert_eq!(candidates[0].kind, AgentKind::OpenCode);
        assert_eq!(
            candidates[0].recap.as_deref(),
            Some("What it is really about")
        );
        assert_eq!(
            candidates[0].first_message.as_deref(),
            Some("first opencode prompt")
        );
        assert_eq!(
            candidates[0].last_message.as_deref(),
            Some("The keeper spawn is what fails.")
        );
        // The one runtime with no file to point anybody at.
        assert!(candidates[0].source_path.is_empty());
        // Written the way every other runtime writes a time, so the sort and
        // the "has this moved on?" check both still work.
        assert_eq!(candidates[0].updated_at, "2026-08-25T12:03:22.199Z");
        // A name it has not given yet is no name, and what the runtime files
        // under the person's own role is not the person talking.
        assert_eq!(candidates[1].recap, None);
        assert_eq!(candidates[1].first_message, None);
    }

    #[test]
    fn codex_resume_candidates_exclude_newer_subagent_threads() {
        let sessions = concat!(
            "\u{1e}SESSION\n",
            "/home/test/.codex/sessions/rollout-main.jsonl\n",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"main-thread\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T09:00:00Z\",\"source\":\"cli\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"main prompt\"}}\n",
            "\u{1e}SESSION\n",
            "/home/test/.codex/sessions/rollout-subagent.jsonl\n",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"subagent-thread\",\"cwd\":\"/work/project\",\"timestamp\":\"2026-07-20T10:00:00Z\",\"source\":{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"main-thread\",\"depth\":1}}}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"delegated prompt\"}}\n"
        );

        let candidates = parse_resume_candidates(AgentKind::Codex, "/work/project", sessions);

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "main-thread");
        assert_eq!(candidates[0].first_message.as_deref(), Some("main prompt"));
    }

    #[test]
    fn builds_runtime_specific_resume_commands() {
        let command = CommandConfig {
            command: "codex".into(),
            args: vec!["--full-auto".into()],
            ..CommandConfig::default()
        };
        assert_eq!(
            command_line(&command, AgentKind::Codex, false, Some("session id"), None),
            format!(
                "codex --full-auto --no-alt-screen {} resume 'session id'",
                shell_join(
                    &codex_terminal_args()
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                )
            )
        );
        let command = CommandConfig {
            command: "claude".into(),
            args: Vec::new(),
            ..CommandConfig::default()
        };
        assert_eq!(
            command_line(&command, AgentKind::Claude, false, Some("abc"), None),
            "claude --permission-mode auto --resume abc"
        );
        assert_eq!(
            command_line(
                &command,
                AgentKind::Claude,
                false,
                None,
                Some("Read /tmp/source history.jsonl")
            ),
            "claude --permission-mode auto 'Read /tmp/source history.jsonl'"
        );
        let command = CommandConfig {
            command: "pi".into(),
            args: Vec::new(),
            ..CommandConfig::default()
        };
        assert_eq!(
            command_line(&command, AgentKind::Pi, false, Some("abc"), None),
            "pi --session abc"
        );
    }

    /// The `-c` pairs every Codex launch carries so its terminal says what
    /// it is doing.
    fn codex_terminal_args() -> Vec<String> {
        CODEX_TERMINAL_CONFIG
            .iter()
            .flat_map(|(setting, value)| ["-c".to_string(), format!("{setting}={value}")])
            .collect()
    }

    fn with_codex_terminal(base: &[&str]) -> Vec<String> {
        base.iter()
            .map(|argument| (*argument).to_string())
            .chain(codex_terminal_args())
            .collect()
    }

    /// Codex says what it is doing through its terminal title and its
    /// notifications only when asked, so every launch asks — unless the config
    /// already speaks to a setting, in which case it is the config's call.
    #[test]
    fn codex_is_asked_to_report_through_its_terminal_unless_the_config_already_says() {
        let command = CommandConfig {
            command: "codex".into(),
            args: vec![
                "--full-auto".into(),
                "-c".into(),
                "tui.terminal_title=[\"project\"]".into(),
                "-c=tui.notifications=false".into(),
            ],
            ..CommandConfig::default()
        };
        assert_eq!(
            launch_arguments(&command, AgentKind::Codex, false, None, None),
            [
                "--full-auto",
                "-c",
                "tui.terminal_title=[\"project\"]",
                "-c=tui.notifications=false",
                "--no-alt-screen",
                "-c",
                "tui.notification_method=\"osc9\"",
                "-c",
                "tui.notification_condition=\"always\"",
            ]
        );
    }

    /// A session muxloom starts has nobody in front of it, so each runtime is
    /// asked for its own unattended mode. Pi has none to ask for.
    #[test]
    fn a_session_nobody_is_watching_starts_in_the_runtime_unattended_mode() {
        let bare = |command: &str| CommandConfig {
            command: command.into(),
            args: Vec::new(),
            ..CommandConfig::default()
        };

        assert_eq!(
            launch_arguments(&bare("claude"), AgentKind::Claude, false, None, None),
            ["--permission-mode", "auto"]
        );
        assert_eq!(
            launch_arguments(&bare("codex"), AgentKind::Codex, false, None, None),
            with_codex_terminal(&[
                "--sandbox",
                "workspace-write",
                "--ask-for-approval",
                "never",
                "--no-alt-screen"
            ])
        );
        assert_eq!(
            launch_arguments(&bare("opencode"), AgentKind::OpenCode, false, None, None),
            ["--auto"]
        );
        assert!(launch_arguments(&bare("pi"), AgentKind::Pi, false, None, None).is_empty());
    }

    /// `--yolo` is Codex's shorthand for the bypass flag, and a configured one
    /// is a decision about how the session runs. Left out of the conflicts, it
    /// was read as undecided and the unattended pair was added beside it —
    /// which Codex refuses before drawing anything, so a session with it died
    /// on its own argument parser rather than on the work it was given.
    #[test]
    fn a_configured_codex_yolo_is_not_overruled_by_the_unattended_pair() {
        let command = CommandConfig {
            command: "codex".into(),
            args: vec!["--yolo".into()],
            ..CommandConfig::default()
        };
        assert_eq!(
            launch_arguments(&command, AgentKind::Codex, false, None, None),
            with_codex_terminal(&["--yolo", "--no-alt-screen"])
        );
    }

    /// A wrapper is not the runtime, however faithfully it passes its arguments
    /// along. It exists to say how the agent inside it runs — a `cdx` that execs
    /// `codex --dangerously-bypass-approvals-and-sandbox` has already answered
    /// this question, out of sight — and Codex refuses that flag beside the pair
    /// muxloom would otherwise add, so a session started with both never gets
    /// past its own argument parser. A path that ends in the runtime's own name
    /// is still the runtime.
    #[test]
    fn a_wrapper_around_a_runtime_is_left_to_say_how_it_runs() {
        let bare = |command: &str| CommandConfig {
            command: command.into(),
            args: Vec::new(),
            ..CommandConfig::default()
        };

        assert_eq!(
            launch_arguments(&bare("cdx"), AgentKind::Codex, false, None, None),
            with_codex_terminal(&["--no-alt-screen"])
        );
        assert!(launch_arguments(&bare("ccd"), AgentKind::Claude, false, None, None).is_empty());
        assert_eq!(
            launch_arguments(
                &bare("/home/tiger/.local/bin/claude"),
                AgentKind::Claude,
                false,
                None,
                None
            ),
            ["--permission-mode", "auto"]
        );
    }

    /// A mode written into the config is a decision somebody made on purpose,
    /// including the deliberately narrower ones, so the default stands aside —
    /// however the flag is spelled, and whichever half of Codex's pair is set.
    #[test]
    fn a_mode_chosen_in_the_config_is_never_overruled_by_the_default() {
        let with = |command: &str, args: &[&str]| CommandConfig {
            command: command.into(),
            args: args
                .iter()
                .map(|argument| (*argument).to_string())
                .collect(),
            ..CommandConfig::default()
        };

        assert_eq!(
            launch_arguments(
                &with("claude", &["--permission-mode=plan"]),
                AgentKind::Claude,
                false,
                None,
                None
            ),
            ["--permission-mode=plan"]
        );
        // Half the pair is enough: somebody who pinned the sandbox to read-only
        // did not ask for approvals to be turned off underneath it.
        assert_eq!(
            launch_arguments(
                &with("codex", &["--sandbox", "read-only"]),
                AgentKind::Codex,
                false,
                None,
                None
            ),
            with_codex_terminal(&["--sandbox", "read-only", "--no-alt-screen"])
        );
        assert_eq!(
            launch_arguments(
                &with("opencode", &["--auto"]),
                AgentKind::OpenCode,
                false,
                None,
                None
            ),
            ["--auto"]
        );
    }

    #[test]
    fn codex_launches_inline_without_duplicate_flags() {
        let command = CommandConfig {
            command: "codex".into(),
            args: vec!["--no-alt-screen".into(), "--full-auto".into()],
            ..CommandConfig::default()
        };
        assert_eq!(
            launch_arguments(
                &command,
                AgentKind::Codex,
                false,
                None,
                Some("keep this history")
            ),
            {
                let mut expected = with_codex_terminal(&["--no-alt-screen", "--full-auto"]);
                expected.push("keep this history".into());
                expected
            }
        );
    }

    #[test]
    fn temporary_codex_disables_transcript_persistence_for_only_that_launch() {
        let command = CommandConfig {
            command: "codex".into(),
            args: vec!["--full-auto".into()],
            ..CommandConfig::default()
        };

        assert_eq!(
            launch_arguments(&command, AgentKind::Codex, true, None, None),
            with_codex_terminal(&[
                "--full-auto",
                "--no-alt-screen",
                "-c",
                "history.persistence=\"none\""
            ])
        );
        assert_eq!(
            launch_arguments(&command, AgentKind::Codex, false, None, None),
            with_codex_terminal(&["--full-auto", "--no-alt-screen"])
        );
        assert!(is_temporary_session_id("muxloomd-temporal-codex-1"));
        assert!(is_temporary_session_id("muxloom-temporal-codex-1"));
        assert!(!is_temporary_session_id("muxloomd-codex-1"));
    }

    /// Placing a file creates the directories the agent expects and never
    /// silently overwrites: whatever was there is kept beside the new copy.
    #[test]
    fn placing_a_file_creates_its_directory_and_keeps_what_it_replaces() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("muxloom-place-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("restored.jsonl");
        fs::write(&source, b"{\"role\":\"user\"}\n").unwrap();
        let destination = root.join("home/.codex/sessions/2026/08/09/rollout-x.jsonl");

        let runtime = Runtime::new(&crate::config::Config::default());
        let target = Target::local();
        let path = destination.to_string_lossy().to_string();
        runtime.place_file(&target, &source, &path).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"{\"role\":\"user\"}\n");

        // A second placement of different content keeps the first alongside.
        fs::write(&source, b"{\"role\":\"assistant\"}\n").unwrap();
        runtime.place_file(&target, &source, &path).unwrap();
        assert_eq!(
            fs::read(&destination).unwrap(),
            b"{\"role\":\"assistant\"}\n"
        );
        let kept = fs::read_dir(destination.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".muxloom-replaced-")
            });
        assert!(
            kept,
            "the replaced transcript must be kept beside the new one"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn filename_search_supports_substrings_and_star_globs() {
        assert!(filename_matches_pattern("Main.RS", "main"));
        assert!(filename_matches_pattern("main.rs", "*.rs"));
        assert!(filename_matches_pattern("job.rs", "j**.rs"));
        assert!(!filename_matches_pattern("job.md", "j**.rs"));
        assert_eq!(
            relative_search_path("/work/project", "/work/project/src/main.rs"),
            "src/main.rs"
        );
    }

    /// The home variables for one test, put back when it ends.
    struct HomeEnvironment {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl HomeEnvironment {
        fn without_home() -> Self {
            let names = ["HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH"];
            let saved = names
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect();
            // SAFETY: this suite runs one test at a time, and the guard puts
            // every value back before the next test can look.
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

    impl Drop for HomeEnvironment {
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

    #[test]
    fn a_missing_home_refuses_to_resolve_a_local_target_path() {
        let _environment = HomeEnvironment::without_home();
        let runtime = Runtime::new(&crate::config::Config::default());
        let error = runtime
            .home_relative_path(&Target::local(), ".local/bin/agent")
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("HOME is unavailable while resolving a target path"),
            "unexpected refusal: {error:#}"
        );
    }

    #[test]
    fn a_windows_profile_resolves_a_local_target_path() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let profile = std::env::temp_dir().join(format!(
            "muxloom-target-path-{}-{nonce}",
            std::process::id()
        ));
        let environment = HomeEnvironment::without_home();
        environment.set("USERPROFILE", &profile);
        let runtime = Runtime::new(&crate::config::Config::default());
        assert_eq!(
            runtime
                .home_relative_path(&Target::local(), ".local/bin/agent")
                .unwrap(),
            format!("{}/.local/bin/agent", profile.display())
        );
    }

    #[cfg(feature = "controller")]
    #[test]
    fn a_missing_home_refuses_the_local_runtime_installation() {
        let _environment = HomeEnvironment::without_home();
        let error = local_install_home().unwrap_err();
        assert!(
            format!("{error:#}")
                .contains("HOME is unavailable while installing the local agent runtime"),
            "unexpected refusal: {error:#}"
        );
    }

    #[cfg(feature = "controller")]
    #[test]
    fn a_windows_profile_locates_the_local_runtime_installation() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let profile = std::env::temp_dir().join(format!(
            "muxloom-runtime-install-{}-{nonce}",
            std::process::id()
        ));
        let environment = HomeEnvironment::without_home();
        environment.set("USERPROFILE", &profile);
        assert_eq!(local_install_home().unwrap(), profile);
    }

    #[test]
    fn agy_launch_arguments_and_unattended_mode() {
        let default = crate::config::Config::default()
            .agents
            .get(AgentKind::Agy)
            .clone();
        assert_eq!(
            launch_arguments(&default, AgentKind::Agy, false, None, Some("fix bugs")),
            vec!["--mode", "auto", "--prompt-interactive", "fix bugs"]
        );
        assert_eq!(
            launch_arguments(&default, AgentKind::Agy, false, Some("conv-42"), None),
            vec!["--mode", "auto", "--resume", "conv-42"]
        );
        let mut custom = default.clone();
        custom.args = vec!["--dangerously-skip-permissions".into()];
        assert_eq!(
            launch_arguments(&custom, AgentKind::Agy, false, None, None),
            vec!["--dangerously-skip-permissions"]
        );
        let mut wrapper = default;
        wrapper.command = "/usr/local/bin/my-agy-wrapper".into();
        assert!(launch_arguments(&wrapper, AgentKind::Agy, false, None, None).is_empty());
    }

    // `composer_text` belongs to the daemon's screen reading, which is unix
    // only; on Windows the test has nothing to call.
    #[cfg(unix)]
    #[test]
    fn agy_composer_reads_empty_placeholder_and_draft() {
        let ready = "────────────────────────\n❯ Ask anything, @ to mention, / for actions\n────────────────────────";
        assert_eq!(composer(AgentKind::Agy, ready), Some(Composer::Ready));
        let occupied = "────────────────────────\n» draft message\n────────────────────────";
        assert_eq!(composer(AgentKind::Agy, occupied), Some(Composer::Occupied));
        assert_eq!(
            composer_text(AgentKind::Agy, occupied).as_deref(),
            Some("draft message")
        );
        assert_eq!(
            composer(AgentKind::Agy, "Working..."),
            Some(Composer::Absent)
        );
    }

    #[test]
    fn agy_release_manifest_accepts_official_bucket_and_rejects_foreign_host() {
        let sha512 = "a".repeat(128);
        let good = serde_json::json!({
            "version": "1.5.27",
            "url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.27/darwin-arm/cli_mac_arm64.tar.gz",
            "sha512": sha512,
        });
        let (version, url, digest) = agy_release_manifest(&good).unwrap();
        assert_eq!(version, "1.5.27");
        assert!(url.starts_with(AGY_PAYLOAD_PREFIX));
        assert_eq!(digest.len(), 128);

        let evil = serde_json::json!({
            "version": "1.5.27",
            "url": "https://evil.example/agy.tar.gz",
            "sha512": sha512,
        });
        assert!(agy_release_manifest(&evil).is_err());
    }

    #[test]
    fn parse_agy_resumes_filters_workspace_and_deduplicates() {
        let raw = "\x1eHOME\n/Users/me\n\x1eHISTORY\n\
            {\"display\":\"hello world\",\"timestamp\":1700000001000,\"workspace\":\"/work/app\",\"conversationId\":\"c-1\"}\n\
            {\"display\":\"/settings\",\"timestamp\":1700000002000,\"workspace\":\"/work/app\",\"conversationId\":\"c-1\",\"type\":\"slash_command\"}\n\
            {\"display\":\"other dir\",\"timestamp\":1700000003000,\"workspace\":\"/work/other\",\"conversationId\":\"c-2\"}\n";
        let candidates = parse_agy_resumes("/work/app", raw);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "c-1");
        assert_eq!(candidates[0].kind, AgentKind::Agy);
        assert_eq!(candidates[0].first_message.as_deref(), Some("hello world"));
        assert!(candidates[0].source_path.ends_with(
            ".gemini/antigravity-cli/brain/c-1/.system_generated/logs/transcript.jsonl"
        ));
    }

    #[test]
    fn profile_switch_plan_moves_subtree_and_refuses_standalone_subagents() {
        let mk = |id: &str,
                  kind: &str,
                  label: &str,
                  parent: Option<&str>,
                  profile: Option<&str>,
                  dead: bool|
         -> DaemonSession {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "kind": kind,
                "path": "/work/lean4kernel",
                "label": label,
                "created_at": 1,
                "dead": dead,
                "archived": dead,
                "working": false,
                "needs_attention": false,
                "parent": parent,
                "profile": profile,
                "thread": format!("conv-{id}"),
            }))
            .unwrap()
        };
        let sessions = vec![
            mk("muxloomd-agy-root", "agy", "lean4kernel", None, None, false),
            mk(
                "muxloomd-agy-c1",
                "agy",
                "prover-1",
                Some("muxloomd-agy-root"),
                None,
                false,
            ),
            mk(
                "muxloomd-term-mid",
                "terminal",
                "shell",
                Some("muxloomd-agy-root"),
                None,
                false,
            ),
            mk(
                "muxloomd-agy-grand",
                "agy",
                "prover-2",
                Some("muxloomd-term-mid"),
                None,
                false,
            ),
            mk(
                "muxloomd-agy-arch",
                "agy",
                "archived-child",
                Some("muxloomd-agy-root"),
                None,
                true,
            ),
            mk("muxloomd-agy-other", "agy", "unrelated", None, None, false),
        ];

        // Switching a direct subagent or grandchild alone must be refused and name the root.
        let err = plan_profile_switch(&sessions, "muxloomd-agy-c1", Some("xinyi"))
            .err()
            .expect("subagent switch refused");
        assert!(err.to_string().contains("lean4kernel"), "{err}");
        let err = plan_profile_switch(&sessions, "muxloomd-agy-grand", Some("xinyi"))
            .err()
            .expect("grandchild switch refused");
        assert!(err.to_string().contains("lean4kernel"), "{err}");

        // Switching root moves root + both live Agy descendants (including across non-Agy intermediate),
        // skips archived/non-Agy/unrelated sessions.
        let plan = plan_profile_switch(&sessions, "muxloomd-agy-root", Some("xinyi")).unwrap();
        assert!(plan.move_root);
        let ids: Vec<&str> = plan.descendants.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["muxloomd-agy-c1", "muxloomd-agy-grand"]);

        // Half-migrated fleet: root is already on `xinyi`, subagents still on `default`.
        // Selecting `xinyi` on root heals the straggler subagents without bouncing root.
        let mut half = sessions;
        half[0].profile = Some("xinyi".into());
        let heal = plan_profile_switch(&half, "muxloomd-agy-root", Some("xinyi")).unwrap();
        assert!(!heal.move_root);
        let heal_ids: Vec<&str> = heal.descendants.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(heal_ids, vec!["muxloomd-agy-c1", "muxloomd-agy-grand"]);
    }

    #[test]
    fn plan_subagent_resumes_walks_bfs_filters_non_resumable_and_skips_superseded() {
        let mk = |id: &str,
                  kind: &str,
                  parent: Option<&str>,
                  created_at: u64,
                  dead: bool,
                  archived: bool,
                  temporary: bool,
                  resumed_to: Option<&str>|
         -> DaemonSession {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "kind": kind,
                "path": "/work/app",
                "label": id,
                "temporary": temporary,
                "created_at": created_at,
                "pid": if dead || archived { serde_json::Value::Null } else { serde_json::json!(42) },
                "dead": dead,
                "archived": archived,
                "working": false,
                "needs_attention": false,
                "parent": parent,
                "resumed_to": resumed_to,
            }))
            .unwrap()
        };

        let sessions = vec![
            mk(
                "muxloomd-agy-root",
                "agy",
                None,
                1,
                false,
                false,
                false,
                None,
            ),
            // Out of creation order to verify deterministic (created_at, id) sort.
            mk(
                "muxloomd-agy-c2",
                "agy",
                Some("muxloomd-agy-root"),
                20,
                true,
                false, // dead but archived=false (e.g. process exited on its own)
                false,
                None,
            ),
            mk(
                "muxloomd-claude-c1",
                "claude",
                Some("muxloomd-agy-root"),
                10,
                true,
                true,
                false,
                None,
            ),
            // Live intermediary with an archived grandchild: intermediary skipped, grandchild included.
            mk(
                "muxloomd-agy-live-mid",
                "agy",
                Some("muxloomd-agy-root"),
                15,
                false,
                false,
                false,
                None,
            ),
            mk(
                "muxloomd-codex-grand",
                "codex",
                Some("muxloomd-agy-live-mid"),
                30,
                true,
                true,
                false,
                None,
            ),
            // Plain terminal intermediary with archived grandchild: terminal skipped, grandchild included.
            mk(
                "muxloomd-terminal-mid",
                "terminal",
                Some("muxloomd-agy-root"),
                16,
                true,
                true,
                false,
                None,
            ),
            mk(
                "muxloomd-agy-under-term",
                "agy",
                Some("muxloomd-terminal-mid"),
                31,
                true,
                true,
                false,
                None,
            ),
            // Temporary scratch chat: skipped.
            mk(
                "muxloomd-agy-temp",
                "agy",
                Some("muxloomd-agy-root"),
                17,
                true,
                true,
                true,
                None,
            ),
            // Superseded stopped alias pointing to another archived child: alias skipped, successor included.
            mk(
                "muxloomd-agy-old",
                "agy",
                Some("muxloomd-agy-root"),
                18,
                true,
                true,
                false,
                Some("muxloomd-agy-new"),
            ),
            mk(
                "muxloomd-agy-new",
                "agy",
                Some("muxloomd-agy-root"),
                19,
                true,
                true,
                false,
                None,
            ),
            // Stopped child whose resumed_to chain leads to a live successor: skipped.
            mk(
                "muxloomd-agy-moved",
                "agy",
                Some("muxloomd-agy-root"),
                21,
                true,
                true,
                false,
                Some("muxloomd-agy-live-succ"),
            ),
            mk(
                "muxloomd-agy-live-succ",
                "agy",
                None,
                22,
                false,
                false,
                false,
                None,
            ),
            // Grandchild under archived c1: must come after depth-1 children.
            mk(
                "muxloomd-pi-grand-c1",
                "pi",
                Some("muxloomd-claude-c1"),
                5,
                true,
                true,
                false,
                None,
            ),
            // Unrelated session: ignored.
            mk(
                "muxloomd-agy-other",
                "agy",
                None,
                2,
                true,
                true,
                false,
                None,
            ),
        ];

        let planned = plan_subagent_resumes(&sessions, "muxloomd-agy-root");
        let ids: Vec<&str> = planned.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "muxloomd-claude-c1",
                "muxloomd-agy-new",
                "muxloomd-agy-c2",
                "muxloomd-pi-grand-c1",
                "muxloomd-codex-grand",
                "muxloomd-agy-under-term",
            ]
        );

        // Cycle safety: two nodes pointing at each other under root terminate cleanly.
        let cyclic = vec![
            mk(
                "muxloomd-agy-root",
                "agy",
                None,
                1,
                false,
                false,
                false,
                None,
            ),
            mk(
                "muxloomd-agy-a",
                "agy",
                Some("muxloomd-agy-root"),
                2,
                true,
                true,
                false,
                None,
            ),
            mk(
                "muxloomd-agy-b",
                "agy",
                Some("muxloomd-agy-a"),
                3,
                true,
                true,
                false,
                None,
            ),
        ];
        let cyclic_ids: Vec<&str> = plan_subagent_resumes(&cyclic, "muxloomd-agy-root")
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(cyclic_ids, vec!["muxloomd-agy-a", "muxloomd-agy-b"]);

        // Depth cap (5) and session cap (32).
        let mut chain = vec![mk(
            "muxloomd-agy-0",
            "agy",
            None,
            0,
            false,
            false,
            false,
            None,
        )];
        for depth in 1..=SUBAGENT_RESUME_MAX_DEPTH + 3 {
            let parent = format!("muxloomd-agy-{}", depth - 1);
            chain.push(mk(
                &format!("muxloomd-agy-{depth}"),
                "agy",
                Some(&parent),
                depth as u64,
                true,
                true,
                false,
                None,
            ));
        }
        assert_eq!(
            plan_subagent_resumes(&chain, "muxloomd-agy-0").len(),
            SUBAGENT_RESUME_MAX_DEPTH
        );

        let mut wide = vec![mk(
            "muxloomd-agy-w",
            "agy",
            None,
            0,
            false,
            false,
            false,
            None,
        )];
        for i in 0..SUBAGENT_RESUME_MAX_SESSIONS + 5 {
            wide.push(mk(
                &format!("muxloomd-agy-w-{i:02}"),
                "agy",
                Some("muxloomd-agy-w"),
                i as u64 + 1,
                true,
                true,
                false,
                None,
            ));
        }
        assert_eq!(
            plan_subagent_resumes(&wide, "muxloomd-agy-w").len(),
            SUBAGENT_RESUME_MAX_SESSIONS
        );
    }

    #[test]
    fn subagent_resume_summary_formats_status_notes() {
        assert_eq!(SubagentResumeSummary::default().status_note(), None);
        assert_eq!(
            SubagentResumeSummary {
                resumed: 1,
                failures: Vec::new(),
            }
            .status_note()
            .as_deref(),
            Some("1 subagent resumed")
        );
        assert_eq!(
            SubagentResumeSummary {
                resumed: 3,
                failures: Vec::new(),
            }
            .status_note()
            .as_deref(),
            Some("3 subagents resumed")
        );
        assert_eq!(
            SubagentResumeSummary {
                resumed: 2,
                failures: vec!["worker-3: missing dir".into()],
            }
            .status_note()
            .as_deref(),
            Some("2 subagents resumed; 1 failed (worker-3: missing dir)")
        );
        assert_eq!(
            SubagentResumeSummary {
                resumed: 0,
                failures: vec!["worker-1: boom".into()],
            }
            .status_note()
            .as_deref(),
            Some("1 subagent failed to resume (worker-1: boom)")
        );
    }

    #[test]
    fn agy_status_distinguishes_working_idle_and_required_input_accurately() {
        let base_activity = |painting: bool, quiet_ms: u64| Activity {
            painting,
            spinner: false,
            blinking: false,
            cursor_hidden: false,
            cursor_shown_once: true,
            title: None,
            quiet_ms,
            notice: None,
            asked: false,
            bell_at: None,
        };

        let rule = "─".repeat(60);
        let working_screen = format!(
            "⣾  Reading file...\n{rule}\n>\n{rule} ctx 69% ──\nesc to cancel                    auto · Orchestrator · Gemini 4 Neon"
        );
        // Active turn stays Working even when PTY is quiet for 30s (LLM thinking / silent tool).
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 30_000),
                &working_screen,
                Some(0),
            ),
            (Status::Working, None)
        );
        // Active turn with braille spinner above composer rule (no footer yet).
        let spinner_only = format!("⣟  Running command...\n{rule}\n>\n{rule} ctx 69% ──");
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 5_000),
                &spinner_only,
                Some(0),
            ),
            (Status::Working, None)
        );
        // Stale adopted replay (quiet_ms == u64::MAX) or wedged past SPINNER_HELD_QUIET_MS reads as Idle.
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, u64::MAX),
                &working_screen,
                Some(0),
            ),
            (Status::Idle, None)
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, SPINNER_HELD_QUIET_MS),
                &working_screen,
                Some(0),
            ),
            (Status::Idle, None)
        );

        // Idle prompt with `? for shortcuts` reads as Idle even during a final burst / resume repaint,
        // and its mode placeholder reads as Composer::Ready.
        let idle_screen = format!(
            "All checks passed.\n{rule}\n> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n{rule} ctx 46% ──\n? for shortcuts                  auto · Orchestrator · Gemini 4 Neon"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(true, 100),
                &idle_screen,
                Some(0),
            ),
            (Status::Idle, None)
        );
        assert_eq!(
            composer(AgentKind::Agy, &idle_screen),
            Some(Composer::Ready)
        );

        // Permission dialog with ASCII `> 1.` selector outranks painting/working even with cursor visible.
        let perm_dialog = format!(
            "{rule}\nRun this command?\n  rm -rf /tmp/build\n> 1. Yes, allow access\n  2. No, deny access\nEsc to cancel"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(true, 100),
                &perm_dialog,
                Some(0),
            ),
            (Status::Waiting, Some("Run this command?".into()))
        );

        // ask_question single-select (`> 1.` / `2.`) and multi-select (`> [ ]` / `[x]`).
        let ask_single = format!(
            "{rule}\nWhich deployment target should I update?\n> 1. (Recommended) Staging\n  2. Production"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 2_000),
                &ask_single,
                Some(0),
            ),
            (
                Status::Waiting,
                Some("Which deployment target should I update?".into())
            )
        );
        let ask_multi = format!(
            "{rule}\nSelect environments to migrate\n> [ ] Staging\n  [x] Canary\n  [ ] Production"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 2_000),
                &ask_multi,
                Some(0),
            ),
            (
                Status::Waiting,
                Some("Select environments to migrate".into())
            )
        );

        // False-positive guard 1: old permission prompt in transcript above an idle composer stays Idle.
        let stale_transcript = format!(
            "Run this command?\n> 1. Yes, allow access\n  2. No, deny access\nDone.\n{rule}\n> Plan mode: research & plan only (shift+tab to cycle)\n{rule} ctx 52% ──\n? for shortcuts                  plan · Gemini 4 Neon"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 5_000),
                &stale_transcript,
                Some(0),
            ),
            (Status::Idle, None)
        );
        assert_eq!(
            composer(AgentKind::Agy, &stale_transcript),
            Some(Composer::Ready)
        );

        // False-positive guard 2: user typing `> 1. fix bug` alone in composer (no sibling options) stays Idle.
        let user_numbered = format!("{rule}\n> 1. fix the bug\n{rule} ctx 40% ──\n? for shortcuts");
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 2_000),
                &user_numbered,
                Some(0),
            ),
            (Status::Idle, None)
        );

        // OSC 9 completion notice (`is ready for input`) must NOT trigger Waiting.
        let mut ready_activity = base_activity(false, 1_000);
        ready_activity.notice = Some(crate::activity::Notice {
            at: 5_000,
            text: "Agy is ready for input".into(),
        });
        ready_activity.asked = true;
        assert_eq!(
            classify_agent_status(AgentKind::Agy, &ready_activity, &idle_screen, Some(1_000)),
            (Status::Idle, None)
        );
    }

    #[test]
    fn agy_status_and_composer_handle_task_strip_working_prompts_and_wrapped_dialogs() {
        let base_activity = |painting: bool, quiet_ms: u64| Activity {
            painting,
            spinner: false,
            blinking: false,
            cursor_hidden: false,
            cursor_shown_once: true,
            title: None,
            quiet_ms,
            notice: None,
            asked: false,
            bell_at: None,
        };
        let rule = "─".repeat(60);

        // 1. User sent a numbered prompt (`> 1. ... / 2. ...`) while Agy is actively working:
        //    must read as Working (never false-Waiting) with Ready composer.
        let working_with_numbered_prompt = format!(
            "{rule}\n> 1.\n  Research max BS=1 decode speed\n  2. Research EXL2/EXL3 lossless quant\n\n▸ Thought for 36s, 3.8k tokens\n● ExitPlanMode(Plan mode is off.)\n⣽  Working...\n└ Tip: Use /help to see all commands.\n{rule}\n>\n{rule} ctx 68% ──\nesc to cancel                     auto · Orchestrator · Gemini 4 Neon"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 8_000),
                &working_with_numbered_prompt,
                Some(0),
            ),
            (Status::Working, None)
        );
        assert_eq!(
            composer(AgentKind::Agy, &working_with_numbered_prompt),
            Some(Composer::Ready)
        );

        // 2. Idle Agy with a background task strip below the `ctx` rule:
        //    composer must read the real empty composer box (`Ready` / `Some("")`),
        //    not the running task line, and status stays Idle.
        let idle_with_task_strip = format!(
            "Waiting for background task.\n{rule}\n>\n{rule} ctx 60% ──\n> ● [09:18:35] python3 hw_lock.py wait --node primary ... running\n{rule}\n? for shortcuts           auto · Orchestrator · 1 task(s) · /tasks"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 4_000),
                &idle_with_task_strip,
                Some(0),
            ),
            (Status::Idle, None)
        );
        assert_eq!(
            composer(AgentKind::Agy, &idle_with_task_strip),
            Some(Composer::Ready)
        );
        #[cfg(unix)]
        assert_eq!(
            composer_text(AgentKind::Agy, &idle_with_task_strip).as_deref(),
            Some("")
        );

        // 3. Working Agy with a background task strip: Working + Ready composer.
        let working_with_task_strip = format!(
            "⡿  Reading file...\n{rule}\n>\n{rule} ctx 62% ──\n  ● [09:33:45] grep -rn pattern /work ... running\n{rule}\nesc to cancel             auto · Orchestrator · 1 task(s) · /tasks"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 3_000),
                &working_with_task_strip,
                Some(0),
            ),
            (Status::Working, None)
        );
        assert_eq!(
            composer(AgentKind::Agy, &working_with_task_strip),
            Some(Composer::Ready)
        );

        // 4. Real captured Agy permission dialog with column-0 wrapped options and cursor on option 3.
        let wrapped_perm_dialog = format!(
            "Command\n{rule}\n\nRequesting permission for:\n   git -C /work/Muxloom push origin main\n\nRun this command?\n  1. Yes, run command\n  2. Yes, and always allow in this conversation for commands that\nstart with 'git -C /work/Muxloom push origin main'\n> 3. Yes, and always allow for commands that start with 'git -C\n/work/Muxloom push origin main' (Persist to\nsettings.json)\n  4. No, cancel\n\n  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 2_000),
                &wrapped_perm_dialog,
                Some(0),
            ),
            (Status::Waiting, Some("Run this command?".into()))
        );

        // 5. File-access permission dialog.
        let file_perm_dialog = format!(
            "File Access\n{rule}\nAllow access to this file?\n> 1. Yes, allow access\n  2. No, deny access\n  ↑/↓ Navigate"
        );
        assert_eq!(
            classify_agent_status(
                AgentKind::Agy,
                &base_activity(false, 2_000),
                &file_perm_dialog,
                Some(0),
            ),
            (Status::Waiting, Some("Allow access to this file?".into()))
        );
    }

    #[test]
    fn agy_quota_drain_detection_distinguishes_real_drains_from_manual_stops_and_code() {
        let rule = "─".repeat(60);

        // 1. Real idle composer after automatic quota exhaustion banner (plain or lipgloss-framed).
        let drained_idle = format!(
            "• Working on parser refactor...\n╭{}╮\n│ ⚠ You have exhausted your quota on this model. │\n╰{}╯\n{rule}\n> \n{rule}\n? for shortcuts",
            "─".repeat(50),
            "─".repeat(50)
        );
        assert!(agy_screen_shows_quota_drain(&drained_idle, None));

        let limit_idle = format!(
            "Error: You've reached your quota limit. Resets in 3h 42m.\n{rule}\n> \n{rule}\n? for shortcuts"
        );
        assert!(agy_screen_shows_quota_drain(&limit_idle, None));

        // 2. Interactive quota-exhausted fallback dialog also triggers drain detection.
        let quota_dialog = "Model quota exhausted\nChoose how to continue:\n> 1. Switch to Gemini Flash\n  2. Wait for reset\n  ↑/↓ Navigate";
        assert!(agy_screen_shows_quota_drain(quota_dialog, None));

        // 3. Still working (`esc to cancel`) must NOT trigger mid-turn.
        let still_working = format!(
            "You have exhausted your quota on this model.\n{rule}\n> \n{rule}\nesc to cancel"
        );
        assert!(!agy_screen_shows_quota_drain(&still_working, None));

        // 4. Manual user cancellation (`Step was canceled by user` / `Interrupted`) must NEVER trigger,
        //    even if an earlier line above it mentioned quota!
        let manual_cancel = format!(
            "You have exhausted your quota on this model.\n✕ Step was canceled by user\n{rule}\n> \n{rule}\n? for shortcuts"
        );
        assert!(!agy_screen_shows_quota_drain(&manual_cancel, None));

        let interrupted = format!("⚠ Interrupted\n{rule}\n> \n{rule}\n? for shortcuts");
        assert!(!agy_screen_shows_quota_drain(&interrupted, None));

        // 5. Grep / diff / Rust code lines mentioning quota phrases must NOT false-trigger.
        let grep_output = format!(
            "src/runtime.rs:4950:        \"exhausted your quota\",\n+    const MSG: &str = \"Quota limit reached\";\n42: // Model quota exhausted\n{rule}\n> \n{rule}\n? for shortcuts"
        );
        assert!(!agy_screen_shows_quota_drain(&grep_output, None));

        // 6. Normal permission dialog must NOT trigger.
        let perm_dialog = format!(
            "Command\n{rule}\nRun this command?\n> 1. Yes, run command\n  2. No, deny permission"
        );
        assert!(!agy_screen_shows_quota_drain(&perm_dialog, None));
    }
}
