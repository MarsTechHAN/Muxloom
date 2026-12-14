use std::{fs::File, io::Read, process::ExitCode};

use anyhow::{Result, bail};
use muxloom::{
    daemon::{DaemonPaths, bridge, current_generation, request_status, serve, stop},
    daemon_protocol::{DaemonResponse, PROTOCOL_VERSION},
};
use sha2::{Digest, Sha256};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("muxloomd: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// One session's keeper: internal, launched by the daemon, never by hand.
#[cfg(unix)]
fn keeper_entry() -> Result<()> {
    muxloom::keeper::keeper_main()
}

#[cfg(not(unix))]
fn keeper_entry() -> Result<()> {
    bail!("muxloomd is currently supported on Unix targets")
}

/// Serve this MCP session from the controller instead. `exec` rather than a
/// child process: the agent is already talking to this process's stdin and
/// stdout, and replacing the image hands it the same pipes with nothing left in
/// the middle to keep alive or to lose an error through.
#[cfg(unix)]
fn hand_over(controller: &str) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let error = std::process::Command::new(controller).arg("mcp").exec();
    Err(anyhow::Error::new(error).context(format!("failed to run {controller} mcp")))
}

/// This machine's control surface, over stdio.
///
/// Every agent on this machine has the same entry, and it points here. A
/// moderator is the exception: its work is the fleet, so it is handed to the
/// controller beside this daemon before anything is served, taking over these
/// very pipes. A moderator is a session a person started in a moderator's
/// folder; one another agent put there keeps this surface and its limits.
#[cfg(unix)]
fn mcp_entry(paths: &DaemonPaths) -> Result<()> {
    let session_path = std::env::var("MUXLOOM_SESSION_PATH").ok();
    let daemon = std::env::current_exe().unwrap_or_default();
    let persons_own = muxloom::permissions::own_powers().is_whole();
    if let Some(controller) = muxloom::mcp_register::handover_to_controller(
        &paths.root,
        session_path.as_deref(),
        persons_own,
        &daemon,
    ) {
        return hand_over(&controller);
    }
    let surface = muxloom::control::DaemonControl::new()?;
    muxloom::mcp::serve(
        &surface,
        "muxloomd",
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
    )
}

/// Off Unix there is no daemon to serve a surface for, and no state directory
/// to read one out of: `DaemonPaths` there is a stub with nothing in it.
#[cfg(not(unix))]
fn mcp_entry(_: &DaemonPaths) -> Result<()> {
    bail!("muxloomd is currently supported on Unix targets")
}

fn run() -> Result<()> {
    // Handle stateless commands before discovering state paths so they keep
    // working even when HOME is unset.
    match std::env::args().nth(1).as_deref() {
        Some("keeper") => return keeper_entry(),
        Some("--version" | "-V" | "version") => {
            println!("muxloomd {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("protocol-version") => {
            println!("{PROTOCOL_VERSION}");
            return Ok(());
        }
        Some("generation") => {
            println!("{}", current_generation());
            return Ok(());
        }
        Some("binary-sha256") => {
            let mut executable = File::open(std::env::current_exe()?)?;
            let mut digest = Sha256::new();
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let read = executable.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                digest.update(&buffer[..read]);
            }
            println!("{:x}", digest.finalize());
            return Ok(());
        }
        Some("--help" | "-h" | "help") | None => {
            println!(
                "muxloomd {}\n\nUSAGE:\n    muxloomd serve\n    muxloomd bridge\n    muxloomd mcp\n    muxloomd hook <session-start|pre-invocation|stop>\n    muxloomd register        write this machine's control surface into its agents\n    muxloomd status\n    muxloomd stop            stop the running daemon; sessions keep running\n    muxloomd protocol-version\n    muxloomd generation\n    muxloomd binary-sha256",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        Some("hook") => {
            let sub = std::env::args().nth(2).unwrap_or_default();
            hook_entry(&sub);
            return Ok(());
        }
        _ => {}
    }
    let paths = DaemonPaths::discover()?;
    match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(&paths),
        Some("bridge") => bridge(&paths),
        Some("stop") => stop(&paths),
        Some("mcp") => mcp_entry(&paths),
        Some("status") => {
            match request_status(&paths)? {
                DaemonResponse::Status {
                    pid,
                    uptime_ms,
                    clients,
                } => println!("pid={pid} uptime_ms={uptime_ms} clients={clients}"),
                response => bail!("unexpected status response: {response:?}"),
            }
            Ok(())
        }
        Some("register") => register_this_machine(&paths),
        Some(command) => bail!("unknown command {command:?}"),
        None => unreachable!(),
    }
}

/// Write this machine's control surface into every agent on it — the same
/// step the daemon takes when it starts serving. Running it again is safe:
/// entries that already point here are left alone, and a config that does not
/// parse is left untouched.
///
/// A controller uses this after provisioning a runtime on a target whose own
/// muxloomd is running as a `bridge` (never `serve`), because a bridge never
/// registers its agents for itself. This stand-alone path gives the target the
/// same fleet wiring its own daemon would have, pointing at the muxloomd that
/// is actually on that machine.
#[cfg(unix)]
fn register_this_machine(paths: &DaemonPaths) -> Result<()> {
    let written = muxloom::mcp_register::register_for_this_daemon(paths.is_the_machines_own())?;
    for path in written {
        println!("wrote {}", path.display());
    }
    Ok(())
}

/// Off Unix there is no daemon to write a surface for, and `DaemonPaths` there
/// is a stub with no ownership question to ask: the same answer as every other
/// subcommand here.
#[cfg(not(unix))]
fn register_this_machine(_: &DaemonPaths) -> Result<()> {
    bail!("muxloomd is currently supported on Unix targets")
}

/// Native agent lifecycle hook handler (used by Antigravity CLI `hooks.json`).
///
/// Always fails open by printing `{}` so a stopped daemon or a session started
/// outside muxloom never blocks the agent. Never spawns a daemon.
#[cfg(unix)]
fn hook_entry(subcommand: &str) {
    let output = run_hook(subcommand).unwrap_or_else(|| serde_json::json!({}));
    println!("{output}");
}

#[cfg(not(unix))]
fn hook_entry(_: &str) {
    println!("{{}}");
}

#[cfg(unix)]
fn run_hook(subcommand: &str) -> Option<serde_json::Value> {
    let session_id = std::env::var("MUXLOOM_SESSION_ID")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())?;
    let paths = DaemonPaths::discover().ok()?;
    match subcommand {
        "session-start" => hook_session_start(&paths, &session_id),
        "pre-invocation" => hook_pre_invocation(&paths, &session_id),
        "stop" => hook_stop(&paths, &session_id),
        _ => None,
    }
}

#[cfg(unix)]
fn hook_transact(
    paths: &DaemonPaths,
    request: &muxloom::daemon_protocol::DaemonRequest,
) -> Option<DaemonResponse> {
    use muxloom::daemon_protocol::{Frame, FrameKind};
    use std::{os::unix::net::UnixStream, time::Duration};

    let mut stream = UnixStream::connect(&paths.socket).ok()?;
    let timeout = Some(Duration::from_secs(2));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    Frame::json(FrameKind::Request, 0, 1, request)
        .ok()?
        .write_to(&mut stream)
        .ok()?;
    loop {
        let frame = Frame::read_from(&mut stream).ok()??;
        if frame.kind == FrameKind::Response && frame.request_id == 1 {
            return frame.decode_json().ok();
        }
    }
}

#[cfg(unix)]
fn hook_session_start(paths: &DaemonPaths, session_id: &str) -> Option<serde_json::Value> {
    use muxloom::daemon_protocol::DaemonRequest;

    let env_non_empty = |key: &str| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let own_path = env_non_empty("MUXLOOM_SESSION_PATH");
    let parent = env_non_empty("MUXLOOM_PARENT_SESSION");
    let parent_machine = env_non_empty("MUXLOOM_SESSION_PARENT_MACHINE");
    let task_root = env_non_empty("MUXLOOM_TASK_ROOT");
    let role = env_non_empty("MUXLOOM_SESSION_ROLE");

    let mut identity = format!("Muxloom session: id={session_id}");
    if let Some(dir) = own_path.as_deref() {
        identity.push_str(&format!(" dir={dir}"));
    }
    if let Some(role) = role.as_deref() {
        identity.push_str(&format!(" role={role}"));
    }
    if let Some(parent) = parent.as_deref() {
        if let Some(machine) = parent_machine.as_deref() {
            identity.push_str(&format!(" parent={machine}:{parent}"));
        } else {
            identity.push_str(&format!(" parent={parent}"));
        }
    }
    if let Some(root) = task_root.as_deref() {
        identity.push_str(&format!(" task_root={root}"));
    }

    let mut peers = Vec::new();
    if let Some(DaemonResponse::Sessions { sessions }) = hook_transact(
        paths,
        &DaemonRequest::ListSessions {
            live_only: true,
            only: None,
        },
    ) {
        for session in sessions {
            if session.archived || session.id == session_id {
                continue;
            }
            let relation = if parent.as_deref() == Some(session.id.as_str()) {
                Some("parent")
            } else if session.parent.as_deref() == Some(session_id) {
                Some("child")
            } else if task_root.is_some() && session.task_root == task_root {
                Some("sibling")
            } else if own_path.as_deref() == Some(session.path.as_str()) {
                Some("folder_peer")
            } else {
                None
            };
            let Some(relation) = relation else {
                continue;
            };
            let tag = session
                .role
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    let trimmed = session.label.trim();
                    (!trimmed.is_empty()).then_some(trimmed)
                })
                .unwrap_or("unnamed");
            peers.push(format!(
                "{} ({}, {}, {})",
                session.id, session.kind, relation, tag
            ));
            if peers.len() >= 6 {
                break;
            }
        }
    }

    let mut message = identity;
    if !peers.is_empty() {
        message.push_str("\nActive collaborators on this machine: ");
        message.push_str(&peers.join("; "));
    }
    Some(serde_json::json!({
        "injectSteps": [{
            "systemMessage": {
                "systemMessage": message
            }
        }]
    }))
}

#[cfg(unix)]
fn hook_pre_invocation(paths: &DaemonPaths, session_id: &str) -> Option<serde_json::Value> {
    use muxloom::daemon_protocol::DaemonRequest;

    let DaemonResponse::SessionInbox { envelopes, .. } = hook_transact(
        paths,
        &DaemonRequest::DrainSessionInbox {
            session_id: session_id.to_string(),
        },
    )?
    else {
        return None;
    };
    if envelopes.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "injectSteps": [{
            "systemMessage": {
                "systemMessage": envelopes.join("\n\n")
            }
        }]
    }))
}

#[cfg(unix)]
fn hook_stop(paths: &DaemonPaths, session_id: &str) -> Option<serde_json::Value> {
    use muxloom::daemon_protocol::DaemonRequest;

    let mut stdin_buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin_buf);
    if let Ok(payload) = serde_json::from_str::<serde_json::Value>(&stdin_buf) {
        if payload
            .get("continuationActive")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return None;
        }
        if payload
            .get("terminationReason")
            .and_then(serde_json::Value::as_str)
            == Some("USER_CANCELED")
        {
            return None;
        }
    }

    let DaemonResponse::SessionInbox { envelopes, .. } = hook_transact(
        paths,
        &DaemonRequest::DrainSessionInbox {
            session_id: session_id.to_string(),
        },
    )?
    else {
        return None;
    };
    if envelopes.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "decision": "continue",
        "reason": envelopes.join("\n\n")
    }))
}
