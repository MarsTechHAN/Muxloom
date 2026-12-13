#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::Command,
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use muxloom::{
    config::{CommandConfig, Config},
    model::{AgentKind, LaunchRequest, Target},
    runtime::Runtime,
    terminal_session::TerminalSession,
};

/// An environment variable set for as long as the guard lives, then put back.
///
/// Only held around a probe: a test that forces `LC_ALL=C` proves the discovery
/// does not depend on the shell's locale, without leaving the whole suite in a
/// locale it did not choose.
struct Environment {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl Environment {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: the value is put back before the guard leaves this scope.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        // SAFETY: as above.
        match &self.previous {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

struct SessionGuard<'a> {
    runtime: &'a Runtime,
    target: &'a Target,
    session_id: String,
}

/// A muxloomd of this build, serving a state directory of its own.
///
/// Without one, every launch here reaches the daemon this machine is really
/// using: the tests would open sessions in the developer's own fleet, and
/// whatever is wrong with that daemon — an install moved out from under it,
/// a build old enough to lack what is being tested — is reported as a failure
/// of the code under test. A daemon takes its state directory from its
/// environment and the bridge is spawned deep inside the runtime, so the one
/// place a caller can get in front of it is `companion_command`: point it at a
/// wrapper that exports the directory and hands over to the built binary.
struct PrivateDaemon {
    root: PathBuf,
    wrapper: PathBuf,
}

impl PrivateDaemon {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // Not the platform temp directory: a unix socket path may not exceed
        // about a hundred bytes, and macOS hands out per-user temp directories
        // that spend half of that before the daemon has named anything.
        let root = PathBuf::from("/tmp").join(format!("mxt-{}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("state")).unwrap();
        let wrapper = root.join("muxloomd");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 MUXLOOMD_STATE_DIR='{state}'\n\
                 MUXLOOM_MCP_REGISTER=0\n\
                 export MUXLOOMD_STATE_DIR MUXLOOM_MCP_REGISTER\n\
                 exec '{daemon}' \"$@\"\n",
                state = root.join("state").display(),
                daemon = env!("CARGO_BIN_EXE_muxloomd"),
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        Self { root, wrapper }
    }

    fn config(&self) -> Config {
        Config {
            companion_command: self.wrapper.display().to_string(),
            ..Config::default()
        }
    }
}

impl Drop for PrivateDaemon {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(self.root.join("state/muxloomd.pid"))
            && let Ok(pid) = pid.trim().parse::<i32>()
        {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

static TMUX_TEST_LOCK: Mutex<()> = Mutex::new(());

/// One failure must stay one failure. A test that panics while holding the
/// lock poisons it, and every test after it would report the poison instead of
/// its own result, burying the report that actually explains anything.
fn tmux_test_lock() -> MutexGuard<'static, ()> {
    TMUX_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The reason the last launch on this target fell back, as the bridge recorded
/// it. Without it a fallback only shows up as the tmux session it left behind.
fn fallback_notice(runtime: &Runtime, target: &Target) -> String {
    runtime
        .bridge_pool()
        .take_notice(&target.id)
        .unwrap_or_else(|| "the bridge recorded no fallback notice".into())
}

/// The runtime probe now takes one command per agent runtime. The tests only
/// care that the probe runs, so every runtime looks for `sh`.
fn probe_commands() -> Vec<(AgentKind, String)> {
    AgentKind::agents()
        .map(|kind| (kind, "sh".into()))
        .collect()
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        let _ = self.runtime.kill(self.target, &self.session_id);
    }
}

#[test]
fn local_session_survives_agent_exit_and_is_discoverable() {
    let _test_lock = tmux_test_lock();
    let daemon = PrivateDaemon::new();
    let config = daemon.config();
    let runtime = Runtime::new(&config);
    let target = Target::local();
    let request = LaunchRequest {
        target: target.clone(),
        kind: AgentKind::Codex,
        path: std::env::temp_dir().display().to_string(),
        label: "integration smoke".into(),
        temporary: false,
        resume_id: None,
        revive: None,
        initial_prompt: None,
        parent: None,
        powers: None,
        profile: None,
    };
    // Nothing keeps this child alive for the launch to finish against: it is
    // gone by the time the daemon has connected to its keeper, as often as
    // not. That is the point — a session has to survive an agent that exits
    // instantly just as much as one that lingers.
    let command = CommandConfig {
        command: "sh".into(),
        args: vec!["-c".into(), "printf 'muxloom-smoke\\n'".into()],
        ..CommandConfig::default()
    };

    let session_id = runtime.launch(&request, &command, &[]).unwrap();
    // Whatever the launch produced is this test's to clean up, including the
    // tmux session a fallback would have left behind.
    let _guard = SessionGuard {
        runtime: &runtime,
        target: &target,
        session_id: session_id.clone(),
    };
    // A launch that could not reach muxloomd silently takes the legacy tmux
    // path, and the only trace of it downstream is a tmux session that should
    // not exist. Check the cause before the symptom, or the report blames tmux
    // for a daemon that never came up.
    assert!(
        session_id.starts_with("muxloomd-"),
        "launch fell back to legacy tmux instead of muxloomd: {}",
        fallback_notice(&runtime, &target)
    );
    if Command::new("tmux").arg("-V").output().is_ok() {
        assert!(
            !Command::new("tmux")
                .args(["has-session", "-t", &session_id])
                .output()
                .is_ok_and(|output| output.status.success()),
            "new muxloomd sessions must never appear in tmux ls"
        );
    }

    let mut found = None;
    for _ in 0..20 {
        let (_, sessions) = runtime
            .probe_and_discover(&target, &probe_commands(), &[])
            .unwrap();
        found = sessions
            .into_iter()
            .find(|session| session.id == session_id);
        if found.as_ref().is_some_and(|session| session.dead) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let session = found.expect("launched session should be discoverable");
    assert!(session.dead, "muxloomd should preserve the exited session");
    assert_eq!(session.path, request.path);
    assert_eq!(session.label, request.label);
    let recap = runtime.capture(&target, &session_id, 20).unwrap();
    assert!(
        recap.contains("muxloom-smoke"),
        "recap did not contain command output: {recap:?}"
    );
}

#[test]
fn discovers_legacy_agent_deck_sessions_after_the_rename() {
    let _test_lock = tmux_test_lock();
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("tmux is not installed; skipping integration check");
        return;
    }

    let config = Config {
        companion_command: "definitely-missing-muxloomd".into(),
        ..Config::default()
    };
    let runtime = Runtime::new(&config);
    let target = Target::local();
    let session_id = format!("ad-codex-legacy-{}", std::process::id());
    let path = std::env::temp_dir().display().to_string();
    let status = Command::new("tmux")
        .args(["new-session", "-d", "-s", &session_id, "-c", &path])
        .status()
        .unwrap();
    assert!(status.success());
    let _guard = SessionGuard {
        runtime: &runtime,
        target: &target,
        session_id: session_id.clone(),
    };
    for (name, value) in [
        ("@agentdeck_kind", "codex"),
        ("@agentdeck_path", path.as_str()),
        ("@agentdeck_label", "legacy session"),
        ("@agentdeck_created", "123"),
    ] {
        let status = Command::new("tmux")
            .args(["set-option", "-t", &session_id, name, value])
            .status()
            .unwrap();
        assert!(status.success());
    }

    // tmux replaces the tabs every record is split on with `_` unless its
    // locale names UTF-8, and a remote `sh -lc` often has no locale at all.
    // Forcing the same here is what keeps a regression from passing on a
    // developer machine whose shell happens to be UTF-8.
    let (_, sessions) = {
        let _locale = Environment::set("LC_ALL", "C");
        runtime
            .probe_and_discover(&target, &probe_commands(), &[])
            .unwrap()
    };
    let session = sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("legacy agent-deck session should remain discoverable");
    assert_eq!(session.kind, AgentKind::Codex);
    assert_eq!(session.path, path);
    assert_eq!(session.label, "legacy session");
    assert_eq!(session.created_at, 123);
    let remain = Command::new("tmux")
        .args([
            "show-options",
            "-w",
            "-v",
            "-t",
            &session_id,
            "remain-on-exit",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&remain.stdout).trim(), "on");
}

#[test]
fn missing_local_companion_falls_back_to_a_clearly_identified_tmux_session() {
    let _test_lock = tmux_test_lock();
    if Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("tmux is not installed; skipping integration check");
        return;
    }
    let config = Config {
        companion_command: "definitely-missing-muxloomd".into(),
        ..Config::default()
    };
    let runtime = Runtime::new(&config);
    let target = Target::local();
    let request = LaunchRequest {
        target: target.clone(),
        kind: AgentKind::Codex,
        path: std::env::temp_dir().display().to_string(),
        label: "tmux fallback".into(),
        temporary: false,
        resume_id: None,
        revive: None,
        initial_prompt: None,
        parent: None,
        powers: None,
        profile: None,
    };
    let command = CommandConfig {
        command: "sh".into(),
        args: vec!["-c".into(), "printf fallback-ready; sleep 2".into()],
        ..CommandConfig::default()
    };

    let session_id = runtime.launch(&request, &command, &[]).unwrap();
    let _guard = SessionGuard {
        runtime: &runtime,
        target: &target,
        session_id: session_id.clone(),
    };
    assert!(session_id.starts_with("muxloom-"));
    assert!(
        Command::new("tmux")
            .args(["has-session", "-t", &session_id])
            .status()
            .is_ok_and(|status| status.success())
    );
}

#[test]
fn embedded_pty_attaches_renders_and_accepts_input() {
    let _test_lock = tmux_test_lock();
    let daemon = PrivateDaemon::new();
    let config = daemon.config();
    let runtime = Runtime::new(&config);
    let target = Target::local();
    // The child is a plain shell, so the session must be recorded as a terminal:
    // the attach path only skips the row dump (in favor of the app's own
    // post-resize repaint) for full-screen TUI agent kinds, and a shell never
    // repaints on SIGWINCH.
    let request = LaunchRequest {
        target: target.clone(),
        kind: AgentKind::Terminal,
        path: std::env::temp_dir().display().to_string(),
        label: "pty smoke".into(),
        temporary: false,
        resume_id: None,
        revive: None,
        initial_prompt: None,
        parent: None,
        powers: None,
        profile: None,
    };
    let command = CommandConfig {
        command: "sh".into(),
        args: vec![
            "-c".into(),
            concat!(
                "printf '\\033[?1049h\\033[31mREADY\\033[0m'; ",
                "IFS= read -r line; ",
                "printf '\\033[2J\\033[HREPLY:%s' \"$line\"; sleep 1"
            )
            .into(),
        ],
        ..CommandConfig::default()
    };

    let session_id = runtime.launch(&request, &command, &[]).unwrap();
    let _guard = SessionGuard {
        runtime: &runtime,
        target: &target,
        session_id: session_id.clone(),
    };
    let mut terminal =
        TerminalSession::attach_daemon(runtime.bridge_pool(), &target, &session_id, 60, 12)
            .unwrap();

    wait_for_screen(&mut terminal, "READY");
    for character in "hello".chars() {
        terminal
            .write_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
            .unwrap();
    }
    terminal
        .write_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    wait_for_screen(&mut terminal, "REPLY:hello");
}

#[test]
fn ordinary_terminal_with_empty_command_stays_running() {
    let _test_lock = tmux_test_lock();
    let daemon = PrivateDaemon::new();
    let config = daemon.config();
    let runtime = Runtime::new(&config);
    let target = Target::local();
    let request = LaunchRequest {
        target: target.clone(),
        kind: AgentKind::Terminal,
        path: std::env::temp_dir().display().to_string(),
        label: "ordinary terminal".into(),
        temporary: false,
        resume_id: None,
        revive: None,
        initial_prompt: None,
        parent: None,
        powers: None,
        profile: None,
    };
    let session_id = runtime
        .launch(&request, config.agents.get(AgentKind::Terminal), &[])
        .unwrap();
    let _guard = SessionGuard {
        runtime: &runtime,
        target: &target,
        session_id: session_id.clone(),
    };
    thread::sleep(Duration::from_millis(150));
    let (_, sessions) = runtime
        .probe_and_discover(&target, &probe_commands(), &[])
        .unwrap();
    let session = sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("ordinary terminal should be discoverable");
    assert_eq!(session.kind, AgentKind::Terminal);
    assert!(!session.dead, "login shell should remain interactive");
}

#[test]
fn exited_terminal_is_removed_instead_of_archived() {
    let _test_lock = tmux_test_lock();
    let daemon = PrivateDaemon::new();
    let config = daemon.config();
    let runtime = Runtime::new(&config);
    let target = Target::local();
    let request = LaunchRequest {
        target: target.clone(),
        kind: AgentKind::Terminal,
        path: std::env::temp_dir().display().to_string(),
        label: "short terminal".into(),
        temporary: false,
        resume_id: None,
        revive: None,
        initial_prompt: None,
        parent: None,
        powers: None,
        profile: None,
    };
    let command = CommandConfig {
        command: "sh".into(),
        args: vec!["-c".into(), "exit 0".into()],
        ..CommandConfig::default()
    };
    let session_id = runtime.launch(&request, &command, &[]).unwrap();
    let _guard = SessionGuard {
        runtime: &runtime,
        target: &target,
        session_id: session_id.clone(),
    };

    let mut removed = false;
    for _ in 0..20 {
        let (_, sessions) = runtime
            .probe_and_discover(&target, &probe_commands(), &[])
            .unwrap();
        if !sessions.iter().any(|session| session.id == session_id) {
            removed = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(removed, "dead terminal daemon session was not cleaned up");
}

#[test]
fn live_agent_can_be_archived_before_permanent_removal() {
    let _test_lock = tmux_test_lock();
    let daemon = PrivateDaemon::new();
    let config = daemon.config();
    let runtime = Runtime::new(&config);
    let target = Target::local();
    let request = LaunchRequest {
        target: target.clone(),
        kind: AgentKind::Codex,
        path: std::env::temp_dir().display().to_string(),
        label: "archive lifecycle".into(),
        temporary: false,
        resume_id: None,
        revive: None,
        initial_prompt: None,
        parent: None,
        powers: None,
        profile: None,
    };
    let command = CommandConfig {
        command: "sh".into(),
        args: vec!["-c".into(), "printf 'archive-me\\n'; sleep 30".into()],
        ..CommandConfig::default()
    };
    let session_id = runtime.launch(&request, &command, &[]).unwrap();
    let _guard = SessionGuard {
        runtime: &runtime,
        target: &target,
        session_id: session_id.clone(),
    };
    runtime.archive(&target, &session_id).unwrap();

    let mut archived = None;
    for _ in 0..20 {
        let (_, sessions) = runtime
            .probe_and_discover(&target, &probe_commands(), &[])
            .unwrap();
        archived = sessions
            .into_iter()
            .find(|session| session.id == session_id && session.dead);
        if archived.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let archived = archived.expect("archived pane should remain discoverable");
    assert_eq!(archived.kind, AgentKind::Codex);
    assert_eq!(archived.label, "archive lifecycle");
}

#[test]
fn local_file_manager_lists_previews_uploads_and_downloads() {
    let nonce = format!("{}", std::process::id());
    let root = std::env::temp_dir().join(format!("muxloom-files-{nonce}"));
    let source_root = std::env::temp_dir().join(format!("muxloom-files-source-{nonce}"));
    let downloads = std::env::temp_dir().join(format!("muxloom-files-download-{nonce}"));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&source_root);
    let _ = std::fs::remove_dir_all(&downloads);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(&source_root).unwrap();
    std::fs::write(root.join("README.md"), "# Preview\n\n- item\n").unwrap();
    std::fs::write(root.join("script_without_extension"), "print('preview')\n").unwrap();
    std::fs::write(root.join("src/job.rs"), "fn main() {}\n").unwrap();
    let large: String = (0..40_000).map(|index| format!("line {index}\n")).collect();
    std::fs::write(root.join("large.log"), &large).unwrap();
    let upload = source_root.join("upload.txt");
    std::fs::write(&upload, "uploaded").unwrap();

    let daemon = PrivateDaemon::new();
    let runtime = Runtime::new(&daemon.config());
    let target = Target::local();
    let listing = runtime
        .list_files(&target, &root.display().to_string())
        .unwrap();
    assert_eq!(listing.entries[0].name, "src");
    assert!(
        listing
            .entries
            .iter()
            .any(|entry| entry.name == "README.md")
    );
    let searched = runtime
        .search_files(&target, &root.display().to_string(), "j**.rs")
        .unwrap();
    assert_eq!(searched.entries.len(), 1);
    assert_eq!(searched.entries[0].name, "src/job.rs");
    let preview = runtime
        .preview_file(&target, &root.join("README.md").display().to_string())
        .unwrap();
    assert_eq!(preview.kind, muxloom::model::FilePreviewKind::Markdown);
    assert!(preview.content.contains("# Preview"));
    let extensionless = runtime
        .preview_file(
            &target,
            &root.join("script_without_extension").display().to_string(),
        )
        .unwrap();
    assert_eq!(extensionless.kind, muxloom::model::FilePreviewKind::Text);
    assert!(extensionless.content.contains("print('preview')"));

    // A preview is never cut short: a file well past any single read limit comes
    // back whole, right down to its last line.
    let big = runtime
        .preview_file(&target, &root.join("large.log").display().to_string())
        .unwrap();
    assert!(!big.truncated);
    assert_eq!(big.content.len(), large.len());
    assert!(big.content.ends_with("line 39999\n"));

    assert_eq!(
        runtime
            .upload_files(
                &target,
                std::slice::from_ref(&upload),
                &root.display().to_string()
            )
            .unwrap(),
        vec!["upload.txt".to_string()]
    );
    assert_eq!(
        std::fs::read_to_string(root.join("upload.txt")).unwrap(),
        "uploaded"
    );
    // A second drop of the same name lands beside the first instead of
    // silently replacing it.
    assert_eq!(
        runtime
            .upload_files(
                &target,
                std::slice::from_ref(&upload),
                &root.display().to_string()
            )
            .unwrap(),
        vec!["upload (1).txt".to_string()]
    );
    assert_eq!(
        std::fs::read_to_string(root.join("upload.txt")).unwrap(),
        "uploaded"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("upload (1).txt")).unwrap(),
        "uploaded"
    );
    let downloaded = runtime
        .download_file(
            &target,
            &root.join("README.md").display().to_string(),
            &downloads,
        )
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(downloaded).unwrap(),
        "# Preview\n\n- item\n"
    );

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(source_root);
    let _ = std::fs::remove_dir_all(downloads);
}

#[test]
fn history_reads_do_not_resize_attached_pane_and_full_search_finds_matches() {
    let _test_lock = tmux_test_lock();
    let daemon = PrivateDaemon::new();
    let config = daemon.config();
    let runtime = Runtime::new(&config);
    let target = Target::local();
    let request = LaunchRequest {
        target: target.clone(),
        kind: AgentKind::Codex,
        path: std::env::temp_dir().display().to_string(),
        label: "history and resize".into(),
        temporary: false,
        resume_id: None,
        revive: None,
        initial_prompt: None,
        parent: None,
        powers: None,
        profile: None,
    };
    let command = CommandConfig {
        command: "sh".into(),
        args: vec![
            "-c".into(),
            "i=0; while [ $i -lt 80 ]; do printf 'line-%s\\n' \"$i\"; i=$((i+1)); done; printf '\\033[31;1mstyled-history\\033[0m\\nfull-history-needle\\nREADY\\n'; IFS= read -r line"
                .into(),
        ],
        ..CommandConfig::default()
    };
    let session_id = runtime.launch(&request, &command, &[]).unwrap();
    let _guard = SessionGuard {
        runtime: &runtime,
        target: &target,
        session_id: session_id.clone(),
    };
    let mut terminal =
        TerminalSession::attach_daemon(runtime.bridge_pool(), &target, &session_id, 73, 17)
            .unwrap();
    wait_for_screen(&mut terminal, "READY");
    thread::sleep(Duration::from_millis(100));

    let page = runtime
        .capture_page(&target, &session_id, 0, 50, 140, 40)
        .unwrap();
    let oldest = runtime
        .capture_page(&target, &session_id, 1_000_000_000, 50, 140, 40)
        .unwrap();
    let matches = runtime
        .search_history(&target, &session_id, "full-history-needle", 8)
        .unwrap();
    assert_eq!((page.pane_width, page.pane_height), (73, 17));
    assert!(page.text.contains("READY"));
    assert!(page.text.contains("styled-history"));
    assert!(
        page.text.contains("\x1b["),
        "daemon history capture should retain SGR styling"
    );
    assert_eq!(oldest.offset_from_bottom, oldest.history_size);
    // Reading the log from its beginning leaves nothing above the page,
    // however far the page was asked to reach, so the size it reports is where
    // scrolling stops. Without that the view pages off the top of the session
    // and asks for rows no capture can answer.
    assert_eq!(
        page.oldest_offset(),
        Some(page.history_size),
        "a page read from the start of the log ends the history"
    );
    assert!(
        matches
            .iter()
            .any(|item| item.text.contains("full-history-needle"))
    );
}

#[test]
fn local_directory_listing_and_resume_scan_commands_execute() {
    let _test_lock = tmux_test_lock();
    let daemon = PrivateDaemon::new();
    let config = daemon.config();
    let runtime = Runtime::new(&config);
    let target = Target::local();
    let root = std::env::temp_dir().join(format!("muxloom-picker-{}", std::process::id()));
    std::fs::create_dir_all(root.join("alpha")).unwrap();
    std::fs::create_dir_all(root.join("beta")).unwrap();
    let listing = runtime
        .list_directory(&target, &root.display().to_string())
        .unwrap();
    assert_eq!(listing.directories, ["alpha", "beta"]);

    let cwd = std::env::current_dir().unwrap();
    runtime
        .scan_resumes(&target, AgentKind::Claude, &cwd.display().to_string())
        .unwrap();
    runtime
        .scan_resumes(&target, AgentKind::Codex, &cwd.display().to_string())
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

fn wait_for_screen(terminal: &mut TerminalSession, expected: &str) {
    for _ in 0..100 {
        terminal.drain();
        if terminal.screen().contents().contains(expected) {
            return;
        }
        assert!(
            !terminal.is_closed(),
            "embedded terminal closed unexpectedly"
        );
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "embedded terminal never rendered {expected:?}; screen was {:?}",
        terminal.screen().contents()
    );
}
