//! HTTP/1.1 + encrypted WebSocket server and background daemon lifecycle for `muxloom web`.

use std::{
    fs,
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    config::{Config, State},
    web::{
        backend::WebBackend,
        crypto::{HandshakeError, PBKDF2_ITERATIONS, SessionManager, WebKeyMaterial, unix_ms},
        ipv6::{discover_addresses, render_terminal_qr},
        ws::{EncryptedWs, HttpRequest, read_http_request, write_http_response},
    },
};

const INDEX_HTML: &str = include_str!("assets/index.html");
const STYLE_CSS: &str = include_str!("assets/style.css");
const CRYPTO_JS: &str = include_str!("assets/crypto.js");
const APP_JS: &str = include_str!("assets/app.js");

pub const DEFAULT_WEB_BIND: &str = "[::]:8765";

#[derive(Debug, Clone)]
pub struct WebServeOptions {
    pub bind: String,
    pub password: Option<String>,
    pub rotate_key: bool,
    pub ephemeral: bool,
    pub no_qr: bool,
    pub daemon: bool,
    pub config_path: PathBuf,
    pub state_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebRuntimeInfo {
    pub pid: u32,
    pub bind: String,
    pub port: u16,
    pub auth_mode: String,
    pub started_at_ms: u64,
}

pub struct WebServer {
    listener: TcpListener,
    bound_addr: SocketAddr,
    sessions: Arc<SessionManager>,
    backend: Arc<WebBackend>,
    shutdown: Arc<AtomicBool>,
    runtime_info_path: Option<PathBuf>,
}

impl WebServer {
    pub fn bind(
        bind_addr: &str,
        config: Config,
        state: State,
        state_path: PathBuf,
        key: WebKeyMaterial,
        shutdown: Arc<AtomicBool>,
        runtime_info_path: Option<PathBuf>,
    ) -> Result<Self> {
        let addr: SocketAddr = bind_addr
            .parse()
            .with_context(|| format!("invalid bind address '{bind_addr}' (example: [::]:8765)"))?;
        let listener = TcpListener::bind(addr)
            .with_context(|| format!("failed to bind web server on {addr}"))?;
        listener
            .set_nonblocking(true)
            .context("failed to configure listener nonblocking")?;
        let bound_addr = listener.local_addr()?;
        let sessions = Arc::new(SessionManager::new(key));
        let backend = WebBackend::new(config, state, state_path, Arc::clone(&shutdown))?;

        if let Some(info_path) = &runtime_info_path {
            let info = WebRuntimeInfo {
                pid: std::process::id(),
                bind: bound_addr.to_string(),
                port: bound_addr.port(),
                auth_mode: sessions.auth_mode().as_str().to_string(),
                started_at_ms: unix_ms(),
            };
            if let Some(parent) = info_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(
                info_path,
                serde_json::to_string_pretty(&info).unwrap_or_default(),
            );
        }

        Ok(Self {
            listener,
            bound_addr,
            sessions,
            backend,
            shutdown,
            runtime_info_path,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn sessions(&self) -> &Arc<SessionManager> {
        &self.sessions
    }

    pub fn run(&self) {
        while !self.shutdown.load(Ordering::Relaxed) {
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    let sessions = Arc::clone(&self.sessions);
                    let backend = Arc::clone(&self.backend);
                    let _ = thread::Builder::new()
                        .name("muxloom-web-conn".into())
                        .spawn(move || {
                            handle_connection(stream, peer, sessions, backend);
                        });
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
        if let Some(info_path) = &self.runtime_info_path {
            // Only remove our own PID record.
            if let Ok(raw) = fs::read_to_string(info_path)
                && let Ok(info) = serde_json::from_str::<WebRuntimeInfo>(&raw)
                && info.pid == std::process::id()
            {
                let _ = fs::remove_file(info_path);
            }
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    sessions: Arc<SessionManager>,
    backend: Arc<WebBackend>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let req = match read_http_request(&mut stream) {
        Ok(Some(req)) => req,
        _ => return,
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/" | "/index.html") => {
            let _ = write_http_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes(),
                &[],
            );
        }
        ("GET", "/style.css") => {
            let _ = write_http_response(
                &mut stream,
                200,
                "OK",
                "text/css; charset=utf-8",
                STYLE_CSS.as_bytes(),
                &[],
            );
        }
        ("GET", "/crypto.js") => {
            let _ = write_http_response(
                &mut stream,
                200,
                "OK",
                "application/javascript; charset=utf-8",
                CRYPTO_JS.as_bytes(),
                &[],
            );
        }
        ("GET", "/app.js") => {
            let _ = write_http_response(
                &mut stream,
                200,
                "OK",
                "application/javascript; charset=utf-8",
                APP_JS.as_bytes(),
                &[],
            );
        }
        // Public metadata endpoint: exposes ZERO private fleet or host data.
        ("GET", "/api/info") => {
            let info = json!({
                "version": env!("CARGO_PKG_VERSION"),
                "auth": sessions.auth_mode().as_str(),
                "salt": sessions.salt_b64(),
                "iterations": PBKDF2_ITERATIONS,
                "server_time": unix_ms(),
            });
            let body = serde_json::to_vec(&info).unwrap_or_default();
            let _ = write_http_response(&mut stream, 200, "OK", "application/json", &body, &[]);
        }
        ("POST", "/api/handshake") => match sessions.handshake(peer.ip(), &req.body) {
            Ok(envelope) => {
                let _ = write_http_response(
                    &mut stream,
                    200,
                    "OK",
                    "application/octet-stream",
                    &envelope,
                    &[],
                );
            }
            Err(HandshakeError::RateLimited) => {
                let body = br#"{"error":"too many failed attempts; try again later"}"#;
                let _ = write_http_response(
                    &mut stream,
                    429,
                    "Too Many Requests",
                    "application/json",
                    body,
                    &[],
                );
            }
            Err(HandshakeError::ClockSkew(server_time)) => {
                let body = serde_json::to_vec(&json!({
                    "error": "clock skew",
                    "server_time": server_time,
                }))
                .unwrap_or_default();
                let _ = write_http_response(
                    &mut stream,
                    409,
                    "Conflict",
                    "application/json",
                    &body,
                    &[],
                );
            }
            Err(HandshakeError::Unauthorized(msg)) => {
                let body = serde_json::to_vec(&json!({ "error": msg })).unwrap_or_default();
                let _ = write_http_response(
                    &mut stream,
                    401,
                    "Unauthorized",
                    "application/json",
                    &body,
                    &[],
                );
            }
        },
        ("POST", "/api/rpc") => {
            handle_rpc(&mut stream, &req, &sessions, &backend);
        }
        ("GET", "/ws/terminal") => {
            handle_ws_terminal(stream, &req, &sessions, &backend);
        }
        _ => {
            let _ = write_http_response(
                &mut stream,
                404,
                "Not Found",
                "text/plain; charset=utf-8",
                b"Not Found",
                &[],
            );
        }
    }
}

fn handle_rpc(
    stream: &mut TcpStream,
    req: &HttpRequest,
    sessions: &SessionManager,
    backend: &WebBackend,
) {
    let Some(sid) = req.header("x-muxloom-session") else {
        let _ = write_http_response(
            stream,
            401,
            "Unauthorized",
            "application/json",
            br#"{"error":"missing session"}"#,
            &[],
        );
        return;
    };
    let (plaintext, seq, s2c_key) = match sessions.open_rpc(sid, &req.body) {
        Ok(tuple) => tuple,
        Err(err) => {
            let body = serde_json::to_vec(&json!({ "error": err.to_string() })).unwrap_or_default();
            let _ =
                write_http_response(stream, 401, "Unauthorized", "application/json", &body, &[]);
            return;
        }
    };
    let rpc: Value = match serde_json::from_slice(&plaintext) {
        Ok(v) => v,
        Err(err) => {
            let err_json = serde_json::to_vec(&json!({
                "ok": false,
                "error": format!("invalid json: {err}"),
            }))
            .unwrap_or_default();
            if let Ok(env) = sessions.seal_rpc_response(sid, seq, &s2c_key, &err_json) {
                let _ =
                    write_http_response(stream, 200, "OK", "application/octet-stream", &env, &[]);
            }
            return;
        }
    };
    let method = rpc.get("method").and_then(Value::as_str).unwrap_or("");
    let params = rpc.get("params").cloned().unwrap_or(Value::Null);
    if method == "logout" {
        sessions.invalidate_session(sid);
        let payload = serde_json::to_vec(&json!({ "ok": true })).unwrap_or_default();
        if let Ok(env) = sessions.seal_rpc_response(sid, seq, &s2c_key, &payload) {
            let _ = write_http_response(stream, 200, "OK", "application/octet-stream", &env, &[]);
        }
        return;
    }
    let response_json = match backend.call(method, params) {
        Ok(result) => json!({ "ok": true, "result": result }),
        Err(err) => json!({ "ok": false, "error": err.to_string() }),
    };
    let payload = serde_json::to_vec(&response_json).unwrap_or_default();
    match sessions.seal_rpc_response(sid, seq, &s2c_key, &payload) {
        Ok(env) => {
            let _ = write_http_response(stream, 200, "OK", "application/octet-stream", &env, &[]);
        }
        Err(_) => {
            let _ = write_http_response(
                stream,
                500,
                "Internal Server Error",
                "text/plain",
                b"encryption failure",
                &[],
            );
        }
    }
}

fn handle_ws_terminal(
    mut stream: TcpStream,
    req: &HttpRequest,
    sessions: &SessionManager,
    backend: &WebBackend,
) {
    let Some(sid) = req.query.get("sid") else {
        let _ = write_http_response(
            &mut stream,
            401,
            "Unauthorized",
            "text/plain",
            b"missing sid",
            &[],
        );
        return;
    };
    let Some(wn) = req.query.get("wn") else {
        let _ = write_http_response(
            &mut stream,
            401,
            "Unauthorized",
            "text/plain",
            b"missing wn",
            &[],
        );
        return;
    };
    let (c2s_key, s2c_key) = match sessions.derive_ws_keys(sid, wn) {
        Ok(keys) => keys,
        Err(_) => {
            let _ = write_http_response(
                &mut stream,
                401,
                "Unauthorized",
                "text/plain",
                b"unauthorized",
                &[],
            );
            return;
        }
    };
    let Ok(ws) = EncryptedWs::upgrade(stream, req, sid.clone(), c2s_key, s2c_key) else {
        return;
    };
    backend.serve_terminal_ws(ws);
}

// ---------------------------------------------------------------------------
// CLI entrypoints: run foreground, --daemon background, status, stop
// ---------------------------------------------------------------------------

pub fn runtime_info_path(state_dir: &Path) -> PathBuf {
    state_dir.join("web.json")
}

pub fn serve_cli(options: WebServeOptions) -> Result<()> {
    let state_dir = options
        .state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    if options.daemon {
        return spawn_background(&options, &state_dir);
    }

    let config = Config::load(&options.config_path)?;
    let state = State::load(&options.state_path)?;
    let bind = if options.bind.is_empty() {
        if config.web.bind.trim().is_empty() {
            DEFAULT_WEB_BIND.to_string()
        } else {
            config.web.bind.clone()
        }
    } else {
        options.bind.clone()
    };
    let effective_password = options
        .password
        .clone()
        .or_else(|| {
            std::env::var("MUXLOOM_WEB_PASSWORD")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .or_else(|| (!config.web.password.is_empty()).then(|| config.web.password.clone()));

    let key = WebKeyMaterial::load_or_create(
        &state_dir,
        effective_password.as_deref(),
        options.rotate_key,
        options.ephemeral,
    )?;

    let shutdown = Arc::new(AtomicBool::new(false));
    install_web_signals(Arc::clone(&shutdown));

    let info_path = runtime_info_path(&state_dir);
    let server = WebServer::bind(
        &bind,
        config,
        state,
        options.state_path,
        key.clone(),
        Arc::clone(&shutdown),
        Some(info_path),
    )?;

    print_banner(server.local_addr(), &key, !options.no_qr);
    server.run();
    Ok(())
}

fn spawn_background(options: &WebServeOptions, state_dir: &Path) -> Result<()> {
    fs::create_dir_all(state_dir)?;
    let info_path = runtime_info_path(state_dir);
    if let Some(existing) = read_live_runtime_info(&info_path) {
        println!(
            "muxloom web is already running (pid {}, bound {}).",
            existing.pid, existing.bind
        );
        return status_cli(&options.config_path, &options.state_path, options.no_qr);
    }
    let _ = fs::remove_file(&info_path);

    let exe = std::env::current_exe().context("failed to locate muxloom executable")?;
    let log_path = state_dir.join("web.log");
    let log_file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open {}", log_path.display()))?;
    let log_err = log_file.try_clone()?;

    let mut cmd = Command::new(exe);
    cmd.arg("web")
        .arg("--config")
        .arg(&options.config_path)
        .arg("--no-qr");
    if !options.bind.is_empty() {
        cmd.arg("--bind").arg(&options.bind);
    }
    if options.rotate_key {
        cmd.arg("--rotate-key");
    }
    if options.ephemeral {
        cmd.arg("--ephemeral");
    }
    if let Some(pw) = &options.password {
        cmd.env("MUXLOOM_WEB_PASSWORD", pw);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Start a new session so closing the invoking terminal does not SIGHUP the web daemon.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn().context("failed to launch muxloom web daemon")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            bail!(
                "muxloom web daemon exited immediately ({status}); see {}",
                log_path.display()
            );
        }
        if let Some(info) = read_live_runtime_info(&info_path) {
            println!(
                "muxloom web daemon started (pid {}, log {}).\n",
                info.pid,
                log_path.display()
            );
            return status_cli(&options.config_path, &options.state_path, options.no_qr);
        }
        thread::sleep(Duration::from_millis(50));
    }
    bail!(
        "timed out waiting for muxloom web daemon; check {}",
        log_path.display()
    );
}

pub fn status_cli(config_path: &Path, state_path: &Path, no_qr: bool) -> Result<()> {
    let state_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let info_path = runtime_info_path(&state_dir);
    let Some(info) = read_live_runtime_info(&info_path) else {
        println!("muxloom web is not running.");
        return Ok(());
    };
    let config = Config::load(config_path).unwrap_or_default();
    let pw = std::env::var("MUXLOOM_WEB_PASSWORD")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| (!config.web.password.is_empty()).then(|| config.web.password.clone()));
    let key = WebKeyMaterial::load_or_create(&state_dir, pw.as_deref(), false, false)?;
    let addr: SocketAddr = info
        .bind
        .parse()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0], info.port)));
    println!("muxloom web running (pid {})", info.pid);
    print_banner(addr, &key, !no_qr);
    Ok(())
}

pub fn stop_cli(state_path: &Path) -> Result<()> {
    let state_dir = state_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let info_path = runtime_info_path(&state_dir);
    let Some(info) = read_live_runtime_info(&info_path) else {
        println!("muxloom web is not running.");
        return Ok(());
    };
    stop_pid(info.pid)?;
    let _ = fs::remove_file(&info_path);
    println!("Stopped muxloom web (pid {}).", info.pid);
    Ok(())
}

fn read_live_runtime_info(info_path: &Path) -> Option<WebRuntimeInfo> {
    let raw = fs::read_to_string(info_path).ok()?;
    let info: WebRuntimeInfo = serde_json::from_str(&raw).ok()?;
    pid_alive(info.pid).then_some(info)
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(unix)]
fn stop_pid(pid: u32) -> Result<()> {
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err).context("failed to signal muxloom web process");
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn stop_pid(pid: u32) -> Result<()> {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .status();
    Ok(())
}

fn install_web_signals(shutdown: Arc<AtomicBool>) {
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&shutdown));
    #[cfg(unix)]
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, shutdown);
}

fn print_banner(bound: SocketAddr, key: &WebKeyMaterial, show_qr: bool) {
    let discovered = discover_addresses();
    let fragment = format!("k={}", key.key_b64());
    let urls = discovered.urls(bound, Some(&fragment));
    let primary = discovered.primary_url(bound, Some(&fragment));

    println!("Muxloom Web (E2E ChaCha20-Poly1305 encrypted over HTTP)");
    println!("  Listening:  {bound}");
    println!(
        "  Auth mode:  {}",
        match key.auth_mode {
            crate::web::crypto::AuthMode::Key => "256-bit key (QR / #fragment or key entry)",
            crate::web::crypto::AuthMode::Password =>
                "Password (PBKDF2-HMAC-SHA256) + QR quick-unlock",
        }
    );
    println!("  Access key: {}", key.key_b64());
    println!();
    for (label, url) in &urls {
        println!("  {label:<14} {url}");
    }
    if discovered.global_v6.is_empty() && bound.ip().is_unspecified() {
        println!();
        println!("  Note: no public global IPv6 address was detected on this machine.");
        println!("        LAN/ULA/loopback URLs above are active.");
    }
    if show_qr && let Some(qr_str) = render_terminal_qr(&primary) {
        println!(
            "\nScan to connect ({}):\n",
            primary.split('#').next().unwrap_or(&primary)
        );
        print!("{qr_str}");
    }
    println!("\nNote: the #k=... fragment stays in the browser and is never sent over HTTP.");
    println!("Press Ctrl-C to stop.");
}
