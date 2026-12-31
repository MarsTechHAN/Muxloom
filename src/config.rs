use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::model::{AgentKind, LOCAL_TARGET_ID};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub refresh_interval_ms: u64,
    pub ssh_connect_timeout_secs: u64,
    pub history_limit: usize,
    pub history_chunk_lines: usize,
    /// No longer read. Whether a session waits is read off its terminal's
    /// state — the title its runtime writes, the cursor, the paint rate —
    /// never off words on its screen; the field stays so an older config
    /// still loads.
    #[serde(default, skip_serializing)]
    pub attention_patterns: Vec<String>,
    /// When a subagent session falls onto something only its parent agent can
    /// answer — a permission request, a question, any waiting-for-input state —
    /// muxloom tells the parent instead of making it poll. On by default; turn
    /// it off to keep alerts agent-poll-only.
    pub alerts_to_parent: bool,
    pub ssh_config: String,
    pub environment: String,
    pub reverse_tunnel: String,
    pub companion_command: String,
    pub companion_binary: String,
    /// Check GitHub for a newer release on startup and install it in the
    /// background so the next launch is up to date. `muxloom update` always
    /// works regardless of this setting.
    pub auto_update: bool,
    /// What the startup check does with what it finds: "ask" opens a prompt,
    /// "auto" applies silently (the pre-0.5 behavior), "never" skips the
    /// check. Ignored when `auto_update` is off.
    pub update_prompt: String,
    /// Which builds the check looks at: "auto" (the default) follows the
    /// stream this build came from, so a nightly stays on nightlies and a
    /// release stays on releases. "nightly" asks for the rolling build made
    /// from every green commit on `main`; "stable" asks for tagged releases.
    pub update_channel: String,
    /// How a press-drag-release is read. Lists and modals always follow the
    /// finger; this only decides the terminal pane and the file preview, where
    /// a drag otherwise selects text: "on" swipes to scroll and selects after
    /// a long press, "off" always selects, and "auto" selects until a pointer
    /// jump no mouse produces reveals a touch screen.
    pub touch: String,
    pub agents: AgentCommands,
    pub hosts: BTreeMap<String, HostConfig>,
    /// Local backup of every session's conversation history (see [`BackupConfig`]).
    pub backup: BackupConfig,
    /// What an MCP adapter may do on this machine (see [`McpConfig`]).
    pub mcp: McpConfig,
    /// Encrypted mobile-first web server settings (`muxloom web`).
    pub web: WebConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            refresh_interval_ms: 5_000,
            ssh_connect_timeout_secs: 5,
            history_limit: 1_000_000,
            history_chunk_lines: 500,
            attention_patterns: Vec::new(),
            alerts_to_parent: true,
            ssh_config: "~/.ssh/config".into(),
            environment: String::new(),
            reverse_tunnel: String::new(),
            companion_command: "muxloomd".into(),
            companion_binary: String::new(),
            auto_update: true,
            update_prompt: "ask".into(),
            update_channel: "auto".into(),
            touch: "auto".into(),
            agents: AgentCommands::default(),
            hosts: BTreeMap::new(),
            backup: BackupConfig::default(),
            mcp: McpConfig::default(),
            web: WebConfig::default(),
        }
    }
}

/// Settings for `muxloom web`, the encrypted mobile-first HTTP/IPv6 web UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    /// Socket address to listen on (defaults to dual-stack IPv6 `[::]:8765`).
    pub bind: String,
    /// Optional password for PBKDF2-derived E2E key login (empty = random key).
    pub password: String,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind: "[::]:8765".into(),
            password: String::new(),
        }
    }
}

/// What an agent reaching muxloom through a control surface may do on this
/// machine. The policy lives with the configuration rather than with one
/// adapter because every transport serves the same surface: a denied tool is
/// hidden from the tool list *and* refused when an agent calls it by name.
///
/// Each machine answers for itself — `muxloomd mcp` on a remote host reads
/// that host's config — so a machine can be observation-only while the rest
/// stay writable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Tool names no adapter may offer or run.
    pub denied_tools: Vec<String>,
    /// Deny every tool that changes something: observation only.
    pub read_only: bool,
}

impl McpConfig {
    /// Whether the named tool is denied outright, ignoring the read-only
    /// switch (which the control surface applies to its own write list).
    pub fn denies(&self, tool: &str) -> bool {
        self.denied_tools.iter().any(|denied| denied.trim() == tool)
    }
}

/// Settings for the local history backup that mirrors every session (running and
/// archived) from all machines into `<state>/backup/` as zstd blobs + a JSON
/// index. The mirror is pull-only: the copy is made here and nothing is sent
/// anywhere, except when a machine that lost a session is explicitly asked to
/// take its transcript back, which copies out and leaves the local record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupConfig {
    /// Master switch for the periodic backup.
    pub enabled: bool,
    /// Seconds between backup passes. Captures are append-only, so each pass
    /// only ships the delta.
    pub interval_secs: u64,
    /// Also mirror the raw terminal `.ansi` capture (faithful replay). The
    /// structured transcript is always backed up regardless.
    pub include_ansi: bool,
    /// Per-session cap on the compressed capture blob; older frames are dropped
    /// past this. 0 disables the cap.
    pub ansi_max_bytes: u64,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 300,
            include_ansi: true,
            ansi_max_bytes: 64 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentCommands {
    pub codex: CommandConfig,
    pub claude: CommandConfig,
    pub opencode: CommandConfig,
    pub pi: CommandConfig,
    pub agy: CommandConfig,
    pub terminal: CommandConfig,
}

impl Default for AgentCommands {
    fn default() -> Self {
        Self {
            codex: CommandConfig {
                command: "codex".into(),
                args: Vec::new(),
                install: String::new(),
                sync_files: vec!["~/.codex/config.toml".into(), "~/.codex/auth.json".into()],
            },
            claude: CommandConfig {
                command: "claude".into(),
                args: Vec::new(),
                install: String::new(),
                // Claude keeps its user settings (permissions, hooks) in
                // settings.json and its per-user MCP servers in `claude.json`
                // (the agent-wide `mcpServers`). Both travel, so a fresh
                // install on a target starts with the same model preferences
                // and the same fleet wiring as this machine.
                sync_files: vec!["~/.claude/settings.json".into(), "~/.claude.json".into()],
            },
            // Every agent here is installed from its published release, which
            // muxloom resolves and hands the machine itself. These two keep an
            // install command anyway, as the fallback for a machine muxloom
            // cannot fetch the release for — a platform with no published
            // build, say. npm first because it needs no reachable GitHub, and
            // OpenCode's platform binary lives behind an install script recent
            // npm blocks unless it is named.
            opencode: CommandConfig {
                command: "opencode".into(),
                args: Vec::new(),
                install: "npm install -g --allow-scripts=opencode-ai opencode-ai \
                          || curl -fsSL https://opencode.ai/install | bash"
                    .into(),
                sync_files: vec![
                    "~/.config/opencode/opencode.json".into(),
                    "~/.local/share/opencode/auth.json".into(),
                ],
            },
            pi: CommandConfig {
                command: "pi".into(),
                args: Vec::new(),
                install: "npm install -g --ignore-scripts @earendil-works/pi-coding-agent".into(),
                // Pi's connectivity is its auth and its model/provider
                // preferences; the muxloom bridge extension that drives the
                // fleet is written by `muxloomd register` on the target and is
                // not copied from here, so it points at that machine's own
                // muxloomd.
                sync_files: vec![
                    "~/.pi/agent/auth.json".into(),
                    "~/.pi/agent/settings.json".into(),
                ],
            },
            agy: CommandConfig {
                command: "agy".into(),
                args: Vec::new(),
                install: "curl -fsSL https://antigravity.google/cli/install.sh | bash".into(),
                sync_files: vec![
                    "~/.gemini/antigravity-cli/settings.json".into(),
                    "~/.gemini/antigravity-cli/antigravity-oauth-token".into(),
                    "~/.gemini/config/config.json".into(),
                ],
            },
            terminal: CommandConfig::default(),
        }
    }
}

impl AgentCommands {
    pub fn get(&self, kind: AgentKind) -> &CommandConfig {
        match kind {
            AgentKind::Codex => &self.codex,
            AgentKind::Claude => &self.claude,
            AgentKind::OpenCode => &self.opencode,
            AgentKind::Pi => &self.pi,
            AgentKind::Agy => &self.agy,
            AgentKind::Terminal => &self.terminal,
        }
    }

    pub fn get_mut(&mut self, kind: AgentKind) -> &mut CommandConfig {
        match kind {
            AgentKind::Codex => &mut self.codex,
            AgentKind::Claude => &mut self.claude,
            AgentKind::OpenCode => &mut self.opencode,
            AgentKind::Pi => &mut self.pi,
            AgentKind::Agy => &mut self.agy,
            AgentKind::Terminal => &mut self.terminal,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandConfig {
    pub command: String,
    pub args: Vec<String>,
    pub install: String,
    pub sync_files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    pub codex: Option<CommandConfig>,
    pub claude: Option<CommandConfig>,
    pub opencode: Option<CommandConfig>,
    pub pi: Option<CommandConfig>,
    pub agy: Option<CommandConfig>,
    pub terminal: Option<CommandConfig>,
    pub environment: Option<String>,
    pub reverse_tunnel: Option<String>,
    pub companion_command: Option<String>,
    pub companion_binary: Option<String>,
    /// No longer read; see [`Config::attention_patterns`].
    #[serde(default, skip_serializing)]
    pub attention_patterns: Option<Vec<String>>,
}

impl HostConfig {
    /// The per-runtime override slot, so a caller can set one by kind.
    pub fn slot_mut(&mut self, kind: AgentKind) -> &mut Option<CommandConfig> {
        match kind {
            AgentKind::Codex => &mut self.codex,
            AgentKind::Claude => &mut self.claude,
            AgentKind::OpenCode => &mut self.opencode,
            AgentKind::Pi => &mut self.pi,
            AgentKind::Agy => &mut self.agy,
            AgentKind::Terminal => &mut self.terminal,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let config: Self =
            toml::from_str(&text).with_context(|| format!("invalid TOML in {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        let mut parsed = BTreeMap::new();
        parse_environment(&self.environment, &mut parsed)?;
        validate_reverse_tunnel(&self.reverse_tunnel)?;
        if self.companion_command.trim().is_empty() {
            anyhow::bail!("companion command cannot be empty");
        }
        if !matches!(self.update_prompt.as_str(), "ask" | "auto" | "never") {
            anyhow::bail!("update_prompt must be \"ask\", \"auto\", or \"never\"");
        }
        if !matches!(self.update_channel.as_str(), "auto" | "nightly" | "stable") {
            anyhow::bail!("update_channel must be \"auto\", \"nightly\", or \"stable\"");
        }
        if !matches!(self.touch.as_str(), "auto" | "on" | "off") {
            anyhow::bail!("touch must be \"auto\", \"on\", or \"off\"");
        }
        for (host, host_config) in &self.hosts {
            if let Some(environment) = &host_config.environment {
                parse_environment(environment, &mut parsed)
                    .with_context(|| format!("invalid environment for host {host}"))?;
            }
            if let Some(tunnel) = &host_config.reverse_tunnel {
                validate_reverse_tunnel(tunnel)
                    .with_context(|| format!("invalid reverse tunnel for host {host}"))?;
            }
            if host_config
                .companion_command
                .as_deref()
                .is_some_and(|command| command.trim().is_empty())
            {
                anyhow::bail!("companion command cannot be empty for host {host}");
            }
        }
        Ok(())
    }

    pub fn command_for(&self, host: &str, kind: AgentKind) -> &CommandConfig {
        let override_command = self.hosts.get(host).and_then(|host| match kind {
            AgentKind::Codex => host.codex.as_ref(),
            AgentKind::Claude => host.claude.as_ref(),
            AgentKind::OpenCode => host.opencode.as_ref(),
            AgentKind::Pi => host.pi.as_ref(),
            AgentKind::Agy => host.agy.as_ref(),
            AgentKind::Terminal => host.terminal.as_ref(),
        });
        override_command.unwrap_or_else(|| self.agents.get(kind))
    }

    pub fn environment_for(&self, host: &str) -> Result<Vec<(String, String)>> {
        let mut environment = BTreeMap::new();
        parse_environment(&self.environment, &mut environment)?;
        if let Some(host_environment) = self
            .hosts
            .get(host)
            .and_then(|config| config.environment.as_deref())
        {
            parse_environment(host_environment, &mut environment)?;
        }
        Ok(environment.into_iter().collect())
    }

    pub fn reverse_tunnel_for(&self, host: &str) -> &str {
        self.hosts
            .get(host)
            .and_then(|config| config.reverse_tunnel.as_deref())
            .unwrap_or(&self.reverse_tunnel)
    }

    pub fn companion_command_for(&self, host: &str) -> &str {
        self.hosts
            .get(host)
            .and_then(|config| config.companion_command.as_deref())
            .unwrap_or(&self.companion_command)
    }

    pub fn companion_binary_for(&self, host: &str) -> &str {
        self.hosts
            .get(host)
            .and_then(|config| config.companion_binary.as_deref())
            .unwrap_or(&self.companion_binary)
    }

    pub fn ssh_config_path(&self) -> PathBuf {
        expand_tilde(&self.ssh_config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let text = toml::to_string_pretty(self)?;
        fs::write(path, format!("{text}\n"))
            .with_context(|| format!("failed to write config {}", path.display()))
    }
}

fn parse_environment(value: &str, output: &mut BTreeMap<String, String>) -> Result<()> {
    for assignment in shell_words::split(value).context("invalid environment quoting")? {
        let Some((name, value)) = assignment.split_once('=') else {
            anyhow::bail!("environment entry must use NAME=value: {assignment}");
        };
        if !valid_environment_name(name) {
            anyhow::bail!("invalid environment variable name: {name}");
        }
        output.insert(name.to_string(), value.to_string());
    }
    Ok(())
}

fn valid_environment_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|character| character == '_' || character.is_ascii_alphabetic())
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

fn validate_reverse_tunnel(value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(());
    }
    let fields: Vec<_> = value.split(':').collect();
    if fields.len() != 3 {
        anyhow::bail!("reverse tunnel must use REMOTE_PORT:LOCAL_HOST:LOCAL_PORT");
    }
    let remote_port: u16 = fields[0]
        .parse()
        .context("invalid reverse tunnel remote port")?;
    let local_port: u16 = fields[2]
        .parse()
        .context("invalid reverse tunnel local port")?;
    if remote_port == 0 || local_port == 0 || fields[1].trim().is_empty() {
        anyhow::bail!("reverse tunnel ports and local host must be non-empty");
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub enabled_hosts: BTreeSet<String>,
    pub flatten: bool,
    pub hide_disabled: bool,
    pub machine_width: u16,
    pub agents_width: u16,
    pub file_width: u16,
    pub portrait_terminal_percent: u16,
    pub portrait_machine_percent: u16,
    pub show_archived: bool,
    /// Sessions whose subagents are folded away in the agent list, by session
    /// id. A fold is a view of somebody's own work rather than anything about
    /// the machine, so it belongs here with the rest of the view and comes back
    /// with it.
    pub folded_tasks: BTreeSet<String>,
    /// Whether a successful resume removes the superseded Archived entry.
    pub remove_archive_after_resume: bool,
    /// Last working directory used to launch an agent, per machine (target id).
    pub last_launch_dirs: BTreeMap<String, String>,
    /// Last runtime picked when launching on a machine, so the next launch
    /// there starts on the same one.
    pub last_launch_kinds: BTreeMap<String, AgentKind>,
    /// Custom display names for agents, keyed by session id.
    pub session_labels: BTreeMap<String, String>,
    /// Sessions muxloom itself removed, by machine (target id). A closed agent
    /// and the archive a resume supersedes both leave their conversation in the
    /// local backup, and the backup lists what a machine no longer has as
    /// something the machine lost - so without this the entry that was just
    /// removed comes straight back on the next refresh. The transcript stays in
    /// the store and stays searchable; only the offer to put it back is
    /// withdrawn.
    pub removed_sessions: BTreeMap<String, BTreeSet<String>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            enabled_hosts: BTreeSet::new(),
            flatten: false,
            hide_disabled: false,
            machine_width: 24,
            agents_width: 40,
            file_width: 34,
            portrait_terminal_percent: 65,
            portrait_machine_percent: 45,
            show_archived: false,
            folded_tasks: BTreeSet::new(),
            remove_archive_after_resume: true,
            last_launch_dirs: BTreeMap::new(),
            last_launch_kinds: BTreeMap::new(),
            session_labels: BTreeMap::new(),
            removed_sessions: BTreeMap::new(),
        }
    }
}

impl State {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            let mut state = Self::default();
            state.enabled_hosts.insert(LOCAL_TARGET_ID.into());
            return Ok(state);
        }
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read state {}", path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("invalid state JSON in {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(self)?;
        fs::write(path, format!("{text}\n"))
            .with_context(|| format!("failed to write state {}", path.display()))
    }
}

pub fn default_config_path() -> PathBuf {
    home_dir().join(".config/muxloom/config.toml")
}

pub fn default_state_path() -> PathBuf {
    home_dir().join(".local/state/muxloom/state.json")
}

pub fn default_debug_log_path() -> PathBuf {
    home_dir().join(".local/state/muxloom/debug.log")
}

pub fn legacy_config_path() -> PathBuf {
    home_dir().join(".config/agent-deck/config.toml")
}

pub fn legacy_state_path() -> PathBuf {
    home_dir().join(".local/state/agent-deck/state.json")
}

pub fn migrate_legacy_file(legacy: &Path, current: &Path) -> Result<bool> {
    if current.exists() || !legacy.exists() {
        return Ok(false);
    }
    if let Some(parent) = current.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::copy(legacy, current).with_context(|| {
        format!(
            "failed to migrate legacy file {} to {}",
            legacy.display(),
            current.display()
        )
    })?;
    Ok(true)
}

pub fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        home_dir()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(value)
    }
}

/// This user's home directory when the environment names one.
///
/// `HOME` is what a POSIX shell exports and what the rest of muxloom has
/// always read. Windows does not set it outside a Git-Bash or MSYS shell:
/// Explorer, `cmd` and PowerShell name the profile through `USERPROFILE`,
/// and the classic pair below that is `HOMEDRIVE` + `HOMEPATH`.
///
/// On Windows a value that is not drive-absolute or a UNC share is not a
/// home: Git-Bash's `HOME=/c/Users/ada` is rooted but resolves under the
/// current drive, which is the folder-relative state this resolver exists to
/// leave behind. Such a `HOME` (or `USERPROFILE`) is skipped in favour of the
/// pair that does name an absolute profile.
///
/// `None` means the environment names no usable home at all. Callers that
/// cannot work without one refuse; [`home_dir`] is only for the defaults that
/// have always fallen back to the current directory.
pub(crate) fn home_dir_option() -> Option<PathBuf> {
    home_variable("HOME")
        .and_then(usable_home)
        .or_else(|| home_variable("USERPROFILE").and_then(usable_home))
        .or_else(|| {
            let drive = home_variable("HOMEDRIVE")?;
            let path = home_variable("HOMEPATH")?;
            usable_home(drive.join(path))
        })
}

/// The user's real home directory, unwrapping a muxloom profile's isolated
/// `HOME` (`<state>/profiles/<name>`) when invoked from inside a profiled
/// session.
///
/// A profiled session runs with `HOME=<state>/profiles/<name>` so the agent
/// keeps its own credentials and transcripts, while its `.local` symlink points
/// back to `<real_home>/.local`. Machine-level sites — `DaemonPaths`,
/// `muxloomd serve`, profile management, and MCP registration — must resolve
/// the real home rather than the profile sandbox; otherwise a daemon spawned
/// from inside a profiled agent inherits the longer profile path, which on
/// macOS can push `keepers/<hash>.sock` past the 104-byte `sockaddr_un` limit.
pub(crate) fn real_home_dir_option() -> Option<PathBuf> {
    let home = home_dir_option()?;
    let in_profile_dir = home
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        == Some("profiles");
    if in_profile_dir && let Some(real) = home_variable("MUXLOOM_REAL_HOME").and_then(usable_home) {
        return Some(real);
    }
    Some(unwrap_profile_home(&home).unwrap_or(home))
}

/// If `home` is a muxloom profile sandbox (`<state>/profiles/<name>`) whose
/// `.local` symlink points back to `<real_home>/.local`, return `<real_home>`.
#[cfg(unix)]
fn unwrap_profile_home(home: &Path) -> Option<PathBuf> {
    let parent = home.parent()?;
    if parent.file_name().and_then(|name| name.to_str()) != Some("profiles") {
        return None;
    }
    let target = fs::read_link(home.join(".local")).ok()?;
    if target.file_name().and_then(|name| name.to_str()) != Some(".local") {
        return None;
    }
    let real_home = target.parent()?.to_path_buf();
    (real_home != home && real_home.is_absolute()).then_some(real_home)
}

#[cfg(not(unix))]
fn unwrap_profile_home(_home: &Path) -> Option<PathBuf> {
    None
}

/// [`home_dir_option`] for the paths that have always used `.` when no home
/// was named: the default config, state and debug locations, the legacy
/// migration paths, and `~` expansion in configuration values.
///
/// A site that would otherwise resolve against the launch directory asks
/// [`home_dir_option`] instead.
pub(crate) fn home_dir() -> PathBuf {
    home_dir_option().unwrap_or_else(|| PathBuf::from("."))
}

/// One environment variable as a path, with an empty value read as unset.
fn home_variable(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The Windows requirement, applied only there: on Unix a `HOME` is taken as
/// written, as it always was.
fn usable_home(path: PathBuf) -> Option<PathBuf> {
    if cfg!(windows) && !windows_absolute_home(&path) {
        None
    } else {
        Some(path)
    }
}

/// Whether a Windows home names a location that resolves the same from any
/// working directory: a drive letter, a colon and a slash (`C:\Users\ada`),
/// or a UNC share (`\\server\share`).
///
/// Takes the text of the value, not this process's idea of a path, so the
/// Windows rule can be tested on any host.
fn windows_absolute_home(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    // UNC: a server and a share, both named. `//server/share` is the same
    // shape with forward slashes, which Windows accepts too.
    let Some(rest) = bytes
        .strip_prefix(b"\\\\")
        .or_else(|| bytes.strip_prefix(b"//"))
    else {
        return false;
    };
    let mut parts = rest.split(|byte| matches!(byte, b'\\' | b'/'));
    let server = parts.next().unwrap_or_default();
    let share = parts.next().unwrap_or_default();
    !server.is_empty() && !share.is_empty()
}

pub const EXAMPLE_CONFIG: &str = r#"# muxloom configuration
refresh_interval_ms = 5000
ssh_connect_timeout_secs = 5
history_limit = 1000000
history_chunk_lines = 500
# When a subagent lands on a permission request or a question, tell the agent
# that started it rather than making it poll. On by default.
alerts_to_parent = true
ssh_config = "~/.ssh/config"
environment = ""
reverse_tunnel = ""
companion_command = "muxloomd"
companion_binary = ""
# Check GitHub for a newer release on startup and install it in the background.
auto_update = true
# What the startup check does with what it finds: "ask", "auto", or "never".
update_prompt = "ask"
# Which builds it looks at. "auto" follows the stream this build came from, so
# a nightly stays on nightlies and a release stays on releases. "nightly" asks
# for the rolling build published from every green commit on main; "stable"
# asks for tagged releases only. `muxloom update --nightly` crosses over.
update_channel = "auto"
# Touch screens: lists and modals always follow the finger. This decides the
# terminal pane and the file preview, where a drag otherwise selects text.
# "on" swipes to scroll and selects after a long press, "off" always selects,
# "auto" asks the terminal it runs in and falls back to how the pointer moves.
touch = "auto"

# Local backup of every session's conversation history (running + archived)
# from all machines into ~/.local/state/muxloom/backup/ as compressed blobs.
# Nothing is pushed anywhere on its own; a machine that lost a session can be
# asked to take the transcript back, and the local copy is kept either way.
[backup]
enabled = true
interval_secs = 300
include_ansi = true
# Per-session cap on the compressed terminal capture (0 = unlimited).
ansi_max_bytes = 67108864

# What agents reaching this machine over MCP (`muxloom mcp`, `muxloomd mcp`)
# may do. A denied tool is hidden from the tool list and refused when called
# by name, e.g. denied_tools = ["run_shell", "delete_session"].
[mcp]
denied_tools = []
# Observation only: deny every tool that changes something.
read_only = false

# Chat channels — the WeChat bot or Lark app an agent reaches you through — are
# not configured here. They hold secrets and this file is meant to be readable
# (and committed to a dotfile repository); they live in a 0600 file beside the
# state instead. Bind one in the dashboard: focus the machines panel and press
# c. WeChat takes a scan and about ten seconds.

# Nobody is sitting in front of a session muxloom starts, so each runtime is
# launched in its own unattended mode: Claude `--permission-mode auto`, Codex
# `--sandbox workspace-write --ask-for-approval never`, OpenCode `--auto`, Agy
# `--mode auto`. Name a mode in `args` and that one is used instead — including
# a narrower one.
[agents.codex]
command = "codex"
args = []
install = ""
sync_files = ["~/.codex/config.toml", "~/.codex/auth.json"]

[agents.claude]
command = "claude"
args = []
install = ""
sync_files = ["~/.claude/settings.json", "~/.claude.json"]

# Every agent is installed from its published release, which muxloom resolves
# and hands the machine itself. `install` is the shell command the settings
# panel falls back to when that cannot be done — no published build for the
# platform, or no route to the release from here or from there.
[agents.opencode]
command = "opencode"
args = []
install = "npm install -g --allow-scripts=opencode-ai opencode-ai || curl -fsSL https://opencode.ai/install | bash"
sync_files = ["~/.config/opencode/opencode.json", "~/.local/share/opencode/auth.json"]

[agents.pi]
command = "pi"
args = []
install = "npm install -g --ignore-scripts @earendil-works/pi-coding-agent"
sync_files = ["~/.pi/agent/auth.json", "~/.pi/agent/settings.json"]

[agents.agy]
command = "agy"
args = []
install = "curl -fsSL https://antigravity.google/cli/install.sh | bash"
sync_files = ["~/.gemini/antigravity-cli/settings.json", "~/.gemini/antigravity-cli/antigravity-oauth-token", "~/.gemini/config/config.json"]

# Empty command means the user's SHELL (or /bin/sh).
[agents.terminal]
command = ""
args = []
install = ""
sync_files = []

# Commands can be overridden per SSH alias. Arguments are passed literally.
# [hosts.gpu-box]
# environment = 'HTTP_PROXY=http://proxy:8118 HTTPS_PROXY=http://proxy:8118 NO_PROXY="localhost,.internal"'
# reverse_tunnel = "18118:127.0.0.1:8118"
# companion_command = "~/.local/bin/muxloomd"
# companion_binary = "~/Downloads/muxloomd-x86_64-unknown-linux-musl"

# [hosts.gpu-box.claude]
# command = "/opt/claude/bin/claude"

# Encrypted mobile-first web server (`muxloom web`), serving over IPv6 HTTP
# with application-layer ChaCha20-Poly1305 encryption.
# [web]
# bind = "[::]:8765"
# password = ""
# args = ["--dangerously-skip-permissions"]
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_prompt_accepts_only_its_three_modes() {
        for mode in ["ask", "auto", "never"] {
            let config = Config {
                update_prompt: mode.into(),
                ..Config::default()
            };
            assert!(config.validate().is_ok(), "{mode} must be accepted");
        }
        let config = Config {
            update_prompt: "sometimes".into(),
            ..Config::default()
        };
        assert!(config.validate().is_err());
        assert!(EXAMPLE_CONFIG.contains("update_prompt"));
    }

    #[test]
    fn the_update_channel_follows_this_build_unless_it_names_a_stream() {
        // Nobody is moved onto a cadence they did not ask for: the default
        // keeps a release install on releases and a nightly on nightlies.
        assert_eq!(Config::default().update_channel, "auto");
        for channel in ["auto", "nightly", "stable"] {
            let config = Config {
                update_channel: channel.into(),
                ..Config::default()
            };
            assert!(config.validate().is_ok(), "{channel} must be accepted");
        }
        let config = Config {
            update_channel: "bleeding".into(),
            ..Config::default()
        };
        assert!(config.validate().is_err());
        assert!(EXAMPLE_CONFIG.contains("update_channel = \"auto\""));
    }

    #[test]
    fn subagent_alerts_to_parent_are_on_unless_the_config_says_otherwise() {
        // The stall this fixes is the silent one: a subagent waiting on a
        // permission nobody was told about. Off has to be asked for.
        assert!(Config::default().alerts_to_parent);
        let off: Config = toml::from_str("alerts_to_parent = false\n").unwrap();
        assert!(!off.alerts_to_parent);
        let bare: Config = toml::from_str("").unwrap();
        assert!(bare.alerts_to_parent);
        assert!(EXAMPLE_CONFIG.contains("alerts_to_parent = true"));
    }

    #[test]
    fn built_in_agent_installers_do_not_require_system_download_tools() {
        let config = Config::default();
        // Every agent arrives as a published release muxloom resolves and
        // hands the machine itself, so nothing has to be installed by a
        // machine that has neither npm nor a route to the vendor.
        for kind in AgentKind::agents() {
            assert!(
                kind.has_release_download(),
                "{kind} could only be installed by the machine itself"
            );
        }
        // Where a vendor leaves a platform without a build, `install` is what
        // the settings panel falls back to — never the only way in.
        for kind in [AgentKind::OpenCode, AgentKind::Pi, AgentKind::Agy] {
            assert!(
                !config.agents.get(kind).install.trim().is_empty(),
                "{kind} has no installer to fall back on"
            );
        }
        // A download tool may only appear inside such a fallback installer.
        for line in EXAMPLE_CONFIG.lines().filter(|line| line.contains("curl")) {
            assert!(
                line.starts_with("install ="),
                "the example config reaches for curl outside an installer: {line}"
            );
        }
    }

    #[test]
    fn host_command_overrides_default() {
        let mut config = Config::default();
        config.hosts.insert(
            "gpu".into(),
            HostConfig {
                codex: Some(CommandConfig {
                    command: "/opt/codex".into(),
                    args: vec!["--yolo".into()],
                    ..CommandConfig::default()
                }),
                claude: None,
                opencode: None,
                pi: None,
                agy: None,
                terminal: None,
                environment: None,
                reverse_tunnel: None,
                companion_command: None,
                companion_binary: None,
                attention_patterns: None,
            },
        );
        assert_eq!(
            config.command_for("gpu", AgentKind::Codex).command,
            "/opt/codex"
        );
        assert_eq!(
            config.command_for("gpu", AgentKind::Claude).command,
            "claude"
        );
    }

    #[test]
    fn migrates_legacy_files_without_overwriting_current_state() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("muxloom-migration-{nonce}"));
        let legacy = root.join("agent-deck/state.json");
        let current = root.join("muxloom/state.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "legacy-state").unwrap();

        assert!(migrate_legacy_file(&legacy, &current).unwrap());
        assert_eq!(fs::read_to_string(&current).unwrap(), "legacy-state");

        fs::write(&current, "current-state").unwrap();
        assert!(!migrate_legacy_file(&legacy, &current).unwrap());
        assert_eq!(fs::read_to_string(&current).unwrap(), "current-state");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn machine_environment_overrides_global_shell_assignments() {
        let mut config = Config {
            environment: "HTTP_PROXY=http://global TOKEN='two words'".into(),
            reverse_tunnel: "18118:127.0.0.1:8118".into(),
            ..Config::default()
        };
        config.hosts.insert(
            "gpu".into(),
            HostConfig {
                environment: Some("HTTP_PROXY=http://gpu EXTRA=yes".into()),
                reverse_tunnel: None,
                ..HostConfig::default()
            },
        );
        assert_eq!(
            config.environment_for("gpu").unwrap(),
            [
                ("EXTRA".into(), "yes".into()),
                ("HTTP_PROXY".into(), "http://gpu".into()),
                ("TOKEN".into(), "two words".into()),
            ]
        );
        config.environment = "NOT_AN_ASSIGNMENT".into();
        assert!(config.environment_for("gpu").is_err());
    }

    #[test]
    fn validates_and_overrides_reverse_tunnels() {
        let mut config = Config {
            reverse_tunnel: "18118:127.0.0.1:8118".into(),
            ..Config::default()
        };
        assert!(config.validate().is_ok());
        assert_eq!(config.reverse_tunnel_for("gpu"), "18118:127.0.0.1:8118");
        config.hosts.insert(
            "gpu".into(),
            HostConfig {
                reverse_tunnel: Some("28118:proxy.local:8118".into()),
                ..HostConfig::default()
            },
        );
        assert_eq!(config.reverse_tunnel_for("gpu"), "28118:proxy.local:8118");
        config.hosts.get_mut("gpu").unwrap().reverse_tunnel = Some("bad tunnel".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn old_state_files_receive_new_portrait_divider_defaults() {
        let state: State =
            serde_json::from_str(r#"{"enabled_hosts":[],"machine_width":30,"agents_width":44}"#)
                .unwrap();
        assert_eq!(state.portrait_terminal_percent, 65);
        assert_eq!(state.portrait_machine_percent, 45);
        assert_eq!(state.file_width, 34);
        assert!(state.remove_archive_after_resume);
    }

    /// The environment variables a test reads, put back when the test ends.
    ///
    /// The suite runs one test at a time, and `Drop` restores every value even
    /// when an assertion fails, so a failure here cannot leave the rest of the
    /// run reading a scratch home.
    struct HomeVariables {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl HomeVariables {
        fn clear() -> Self {
            Self::clearing(&["HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH"])
        }

        fn clearing(names: &[&'static str]) -> Self {
            let saved = names
                .iter()
                .map(|name| (*name, env::var_os(name)))
                .collect();
            // SAFETY: the suite runs with one test thread, and the guard puts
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

        fn remove(&self, name: &str) {
            // SAFETY: as above.
            unsafe { env::remove_var(name) };
        }
    }

    impl Drop for HomeVariables {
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
    fn a_missing_home_is_read_from_the_windows_variables() {
        let variables = HomeVariables::clear();
        let profile = env::temp_dir().join("muxloom-windows-profile");
        // Stock Windows: Explorer, `cmd` and PowerShell set `USERPROFILE` and
        // never `HOME`, so every default directory has to find it or start
        // resolving relative to whatever directory the process was launched in.
        variables.set("USERPROFILE", &profile);
        assert_eq!(
            default_config_path(),
            profile.join(".config/muxloom/config.toml")
        );
        assert_eq!(
            default_state_path(),
            profile.join(".local/state/muxloom/state.json")
        );
        assert_eq!(
            default_debug_log_path(),
            profile.join(".local/state/muxloom/debug.log")
        );
        assert_eq!(expand_tilde("~/.ssh/config"), profile.join(".ssh/config"));
        assert!(default_state_path().is_absolute());

        // A launcher that exports an empty `HOME` names no directory either.
        variables.set("HOME", "");
        assert_eq!(home_dir(), profile);

        // The classic pair, when neither `HOME` nor `USERPROFILE` is there.
        variables.remove("HOME");
        variables.remove("USERPROFILE");
        variables.set("HOMEDRIVE", "C:");
        variables.set("HOMEPATH", r"\Users\ada");
        let drive_home = home_dir();
        // Composed with `Path::join`, so the drive prefix and the rooted
        // `HOMEPATH` become the one path Windows means. The expected value is
        // spelled out rather than recomputed with the same `join`, and the
        // Windows-only assertion below is what says it is drive-absolute.
        assert_eq!(drive_home, PathBuf::from(r"C:/\Users\ada"));
        assert_eq!(
            default_state_path(),
            drive_home.join(".local/state/muxloom/state.json")
        );
        #[cfg(windows)]
        {
            assert_eq!(drive_home, PathBuf::from(r"C:\Users\ada"));
            assert!(drive_home.is_absolute());
        }

        // With nothing set at all the current directory remains the answer,
        // the way it always was: no error and no panic.
        variables.remove("HOMEDRIVE");
        variables.remove("HOMEPATH");
        assert_eq!(home_dir(), PathBuf::from("."));
        assert_eq!(
            default_state_path(),
            PathBuf::from(".").join(".local/state/muxloom/state.json")
        );
    }

    /// Only runs on Windows, where the classic pair has a meaning; the
    /// resolver test above checks the same composition on every host.
    #[cfg(windows)]
    #[test]
    fn the_classic_windows_pair_resolves_absolute() {
        let variables = HomeVariables::clear();
        variables.set("HOMEDRIVE", "C:");
        variables.set("HOMEPATH", r"\Users\ada");
        let home = home_dir_option().expect("HOMEDRIVE and HOMEPATH name a home");
        assert_eq!(home, PathBuf::from(r"C:\Users\ada"));
        assert!(home.is_absolute());
    }

    #[test]
    fn a_windows_home_must_be_drive_absolute_or_a_unc_share() {
        for absolute in [
            r"C:\Users\ada",
            "C:/Users/ada",
            r"\\server\share",
            r"\\server\share\ada",
            "//server/share",
        ] {
            assert!(
                windows_absolute_home(Path::new(absolute)),
                "{absolute} names an absolute Windows home"
            );
        }
        for relative in [
            r"C:Users\ada",
            "C:",
            "/c/Users/ada",
            "~/ada",
            r"\\server",
            r"\\",
            "",
        ] {
            assert!(
                !windows_absolute_home(Path::new(relative)),
                "{relative} does not name an absolute Windows home"
            );
        }
    }

    /// A scratch path that no earlier run of this test left behind.
    fn scratch_root(name: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!("muxloom-{name}-{}-{nonce}", std::process::id()))
    }

    /// One Claude transcript filed the way Claude Code files a conversation in
    /// `/work`, so reading the right home is visible in the result.
    fn claude_transcript(home: &Path) {
        let folder = home.join(".claude/projects/-work");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("thread.jsonl"),
            concat!(
                r#"{"type":"user","sessionId":"thread","cwd":"/work","timestamp":"2026-08-19T03:48:05.620Z","message":{"content":[{"type":"text","text":"Fix the recap first."}]}}"#,
                "\n",
                r#"{"type":"assistant","sessionId":"thread","message":{"content":[{"type":"text","text":"Done."}]}}"#,
                "\n",
            ),
        )
        .unwrap();
    }

    #[test]
    fn a_missing_home_is_refused_by_the_sites_that_need_one() {
        let _variables = HomeVariables::clearing(&[
            "HOME",
            "MUXLOOM_REAL_HOME",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "XDG_STATE_HOME",
            "MUXLOOM_MCP_REGISTER",
            "MUXLOOM_TRUST_DIRECTORY",
        ]);

        // The default paths keep the `.` fallback they have always had...
        assert_eq!(home_dir(), PathBuf::from("."));
        assert_eq!(
            default_state_path(),
            PathBuf::from(".").join(".local/state/muxloom/state.json")
        );
        assert_eq!(
            expand_tilde("~/.ssh/config"),
            PathBuf::from(".").join(".ssh/config")
        );

        // ...but a site that cannot work without a real home says so instead
        // of quietly resolving against the directory it was launched from.
        #[cfg(unix)]
        {
            let error = crate::daemon::DaemonPaths::the_machines_own().unwrap_err();
            assert!(
                format!("{error:#}").contains("HOME is not set"),
                "unexpected refusal: {error:#}"
            );
        }
        assert!(crate::native_history::threads_for(AgentKind::Claude, "/work", 0).is_empty());
        let error = crate::mcp_register::register_for_this_daemon(true).unwrap_err();
        assert!(
            format!("{error:#}").contains("no home directory to register an MCP server in"),
            "unexpected refusal: {error:#}"
        );
        let error = crate::mcp_register::trust_directory_for_this_daemon(
            AgentKind::Claude,
            Path::new("/work"),
            true,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("no home directory to record a trusted directory in"),
            "unexpected refusal: {error:#}"
        );
    }

    #[test]
    fn a_windows_profile_is_used_by_the_sites_that_need_a_home() {
        let profile = scratch_root("windows-profile");
        let variables = HomeVariables::clearing(&[
            "HOME",
            "MUXLOOM_REAL_HOME",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "XDG_STATE_HOME",
            "MUXLOOM_MCP_REGISTER",
            "MUXLOOM_TRUST_DIRECTORY",
        ]);
        variables.set("USERPROFILE", &profile);

        assert_eq!(
            default_state_path(),
            profile.join(".local/state/muxloom/state.json")
        );
        #[cfg(unix)]
        assert_eq!(
            crate::daemon::DaemonPaths::the_machines_own().unwrap().root,
            profile.join(".local/state/muxloom")
        );

        claude_transcript(&profile);
        let threads = crate::native_history::threads_for(AgentKind::Claude, "/work", 0);
        assert_eq!(
            threads.len(),
            1,
            "the profile's transcripts were not the ones read"
        );
        assert_eq!(threads[0].id, "thread");

        let written = crate::mcp_register::register_for_this_daemon(true).unwrap();
        assert!(!written.is_empty());
        for path in &written {
            assert!(
                path.starts_with(&profile),
                "{} is outside the profile",
                path.display()
            );
        }
        fs::remove_dir_all(&profile).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn real_home_unwraps_a_profile_sandbox_even_without_muxloom_real_home() {
        let _lock = crate::permissions::test_env::lock();
        let base = scratch_root("real-home-unwrap");
        let real_home = base.join("real");
        let state = real_home.join(".local/state/muxloom");
        let profile_home = state.join("profiles/shihao");
        fs::create_dir_all(&profile_home).unwrap();
        std::os::unix::fs::symlink(real_home.join(".local"), profile_home.join(".local")).unwrap();

        let variables = HomeVariables::clearing(&["HOME", "MUXLOOM_REAL_HOME", "XDG_STATE_HOME"]);
        variables.set("HOME", &profile_home);

        // Even when an older session did not stamp MUXLOOM_REAL_HOME, the
        // `.local` symlink inside `profiles/<name>` leads back to real_home.
        assert_eq!(real_home_dir_option(), Some(real_home.clone()));
        assert_eq!(
            crate::daemon::DaemonPaths::the_machines_own().unwrap().root,
            state
        );

        // When MUXLOOM_REAL_HOME is stamped, it wins directly.
        let explicit = base.join("explicit-real");
        variables.set("MUXLOOM_REAL_HOME", &explicit);
        assert_eq!(real_home_dir_option(), Some(explicit));

        fs::remove_dir_all(&base).unwrap();
    }
}
