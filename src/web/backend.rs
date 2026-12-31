//! Web backend: bridges encrypted HTTP RPC and WebSocket terminal streams to
//! Muxloom's `Runtime`, `State`, `Approvals`, `Talk`, `Profiles`, and `TerminalSession`.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

use crate::{
    approvals::{Approvals, Verdict},
    config::{Config, State},
    model::{
        AgentKind, AgentSession, ConnectionState, FileEntryKind, FilePreviewKind, LOCAL_TARGET_ID,
        LaunchRequest, Probe, Target, own_machine_name,
    },
    runtime::{ProfileOperation, Runtime, is_daemon_session_id, is_temporary_session_id},
    ssh_config,
    talk::{TalkAuthor, TalkDraft, TalkFilter, TalkKind, TalkScope, TalkVoice},
    terminal_session::{EXTRA_DIM, EXTRA_STRIKE, TerminalSession},
    web::{
        crypto::{b64std_encode, unix_ms},
        ws::{EncryptedWs, WsRead},
    },
};

const MAX_DOWNLOAD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
struct MachineCache {
    target: Target,
    enabled: bool,
    state: ConnectionState,
    probe: Probe,
    error: Option<String>,
    sessions: Vec<AgentSession>,
}

struct SharedState {
    config: Config,
    state: State,
    state_path: PathBuf,
    machines: Vec<MachineCache>,
    machine_index: HashMap<String, usize>,
    last_refresh_ms: u64,
    refresh_seq: u64,
}

pub struct WebBackend {
    runtime: Runtime,
    shared: Mutex<SharedState>,
    wake: (Mutex<bool>, Condvar),
    shutdown: Arc<AtomicBool>,
}

impl WebBackend {
    pub fn new(
        config: Config,
        state: State,
        state_path: PathBuf,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Arc<Self>> {
        let mut targets = vec![Target::local()];
        if let Ok(hosts) = ssh_config::load_hosts(&config.ssh_config_path()) {
            for alias in hosts {
                if alias != LOCAL_TARGET_ID {
                    targets.push(Target::ssh(alias));
                }
            }
        }
        let mut machine_index = HashMap::new();
        let mut machines = Vec::with_capacity(targets.len());
        for (idx, target) in targets.into_iter().enumerate() {
            let enabled = state.enabled_hosts.contains(&target.id);
            machine_index.insert(target.id.clone(), idx);
            machines.push(MachineCache {
                target,
                enabled,
                state: if enabled {
                    ConnectionState::Scanning
                } else {
                    ConnectionState::Disabled
                },
                probe: Probe::default(),
                error: None,
                sessions: Vec::new(),
            });
        }
        let runtime = Runtime::new(&config);
        let backend = Arc::new(Self {
            runtime,
            shared: Mutex::new(SharedState {
                config,
                state,
                state_path,
                machines,
                machine_index,
                last_refresh_ms: 0,
                refresh_seq: 0,
            }),
            wake: (Mutex::new(true), Condvar::new()),
            shutdown,
        });

        let bg = Arc::clone(&backend);
        thread::Builder::new()
            .name("muxloom-web-poll".into())
            .spawn(move || bg.poll_loop())
            .context("failed to spawn web poll thread")?;

        Ok(backend)
    }

    pub fn trigger_refresh(&self) {
        let (lock, cvar) = &self.wake;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        cvar.notify_all();
    }

    fn poll_loop(&self) {
        while !self.shutdown.load(Ordering::Relaxed) {
            self.refresh_enabled_targets();
            let interval = {
                let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                Duration::from_millis(guard.config.refresh_interval_ms.clamp(2_000, 30_000))
            };
            let (lock, cvar) = &self.wake;
            let mut woke = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !*woke {
                let (guard, _) = cvar
                    .wait_timeout(woke, interval)
                    .unwrap_or_else(|e| e.into_inner());
                woke = guard;
            }
            *woke = false;
        }
    }

    fn refresh_enabled_targets(&self) {
        struct ProbeJob {
            target: Target,
            commands: Vec<(AgentKind, String)>,
            env: Vec<(String, String)>,
        }
        let jobs: Vec<ProbeJob> = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .machines
                .iter()
                .filter(|m| m.enabled)
                .map(|m| {
                    let commands: Vec<_> = AgentKind::agents()
                        .map(|kind| {
                            (
                                kind,
                                guard.config.command_for(&m.target.id, kind).command.clone(),
                            )
                        })
                        .collect();
                    let env = guard
                        .config
                        .environment_for(&m.target.id)
                        .unwrap_or_default();
                    ProbeJob {
                        target: m.target.clone(),
                        commands,
                        env,
                    }
                })
                .collect()
        };

        for job in jobs {
            let ProbeJob {
                target,
                commands,
                env,
            } = job;
            if self.shutdown.load(Ordering::Relaxed) {
                return;
            }
            let result = self.runtime.probe_and_discover(&target, &commands, &env);
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(&idx) = guard.machine_index.get(&target.id) {
                let machine = &mut guard.machines[idx];
                if !machine.enabled {
                    machine.state = ConnectionState::Disabled;
                    machine.sessions.clear();
                    machine.error = None;
                    continue;
                }
                match result {
                    Ok((probe, sessions)) => {
                        machine.state = ConnectionState::Online;
                        machine.probe = probe;
                        machine.sessions = sessions;
                        machine.error = None;
                    }
                    Err(err) => {
                        machine.state = ConnectionState::Offline;
                        machine.error = Some(err.to_string());
                    }
                }
            }
            guard.last_refresh_ms = unix_ms();
            guard.refresh_seq = guard.refresh_seq.wrapping_add(1);
        }
    }

    /// Resolve a target that MUST be enabled (`AGENTS.md` boundary).
    fn enabled_target(&self, target_id: &str) -> Result<Target> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let id = if target_id.is_empty() || target_id == own_machine_name() {
            LOCAL_TARGET_ID
        } else {
            target_id
        };
        let Some(&idx) = guard.machine_index.get(id) else {
            bail!("unknown machine '{target_id}'");
        };
        let m = &guard.machines[idx];
        if !m.enabled {
            bail!("machine '{}' is disabled", m.target.id);
        }
        Ok(m.target.clone())
    }

    fn approvals_path(&self) -> PathBuf {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.state_path.with_file_name("approvals.json")
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        match method {
            "ping" => Ok(json!({ "ok": true, "time": unix_ms() })),
            "snapshot" => self.rpc_snapshot(),
            "refresh" => {
                if let Some(target_id) = params.get("target").and_then(Value::as_str) {
                    self.refresh_single_target(target_id)?;
                } else {
                    self.refresh_enabled_targets();
                }
                self.rpc_snapshot()
            }
            "machine.toggle" => self.rpc_machine_toggle(&params),
            "agent.launch" => self.rpc_agent_launch(&params),
            "agent.resume_subagents" => self.rpc_agent_resume_subagents(&params),
            "agent.resumes" => self.rpc_agent_resumes(&params),
            "agent.archive" => self.rpc_agent_archive(&params),
            "agent.rename" => self.rpc_agent_rename(&params),
            "agent.send_input" => self.rpc_agent_send_input(&params),
            "agent.screen" => self.rpc_agent_screen(&params),
            "agent.search" => self.rpc_agent_search(&params),
            "profiles.list" => {
                let refresh = params
                    .get("refresh")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let op = if refresh {
                    ProfileOperation::Refresh
                } else {
                    ProfileOperation::List
                };
                self.rpc_profiles(&params, op)
            }
            "profiles.activate" => {
                let name = req_str(&params, "name")?;
                self.rpc_profiles(&params, ProfileOperation::Activate(name))
            }
            "profiles.create" => {
                let name = req_str(&params, "name")?;
                crate::profiles::validate_name(&name)?;
                self.rpc_profiles(&params, ProfileOperation::Create(name))
            }
            "profiles.rename" => {
                let from = req_str(&params, "from")?;
                let to = req_str(&params, "to")?;
                crate::profiles::validate_name(&to)?;
                self.rpc_profiles(&params, ProfileOperation::Rename { from, to })
            }
            "profiles.delete" => {
                let name = req_str(&params, "name")?;
                self.rpc_profiles(&params, ProfileOperation::Delete(name))
            }
            "profiles.switch" => self.rpc_profiles_switch(&params),
            "files.list" => self.rpc_files_list(&params),
            "files.dirs" => self.rpc_files_dirs(&params),
            "files.search" => self.rpc_files_search(&params),
            "files.preview" => self.rpc_files_preview(&params),
            "files.download" => self.rpc_files_download(&params),
            "board.list" => self.rpc_board_list(&params),
            "board.post" => self.rpc_board_post(&params),
            "approvals.list" => self.rpc_approvals_list(),
            "approvals.decide" => self.rpc_approvals_decide(&params),
            _ => bail!("unknown RPC method '{method}'"),
        }
    }

    fn refresh_single_target(&self, target_id: &str) -> Result<()> {
        let target = self.enabled_target(target_id)?;
        let (commands, env) = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let commands: Vec<_> = AgentKind::agents()
                .map(|kind| {
                    (
                        kind,
                        guard.config.command_for(&target.id, kind).command.clone(),
                    )
                })
                .collect();
            let env = guard.config.environment_for(&target.id).unwrap_or_default();
            (commands, env)
        };
        let result = self.runtime.probe_and_discover(&target, &commands, &env);
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&idx) = guard.machine_index.get(&target.id) {
            let machine = &mut guard.machines[idx];
            match result {
                Ok((probe, sessions)) => {
                    machine.state = ConnectionState::Online;
                    machine.probe = probe;
                    machine.sessions = sessions;
                    machine.error = None;
                }
                Err(err) => {
                    machine.state = ConnectionState::Offline;
                    machine.error = Some(err.to_string());
                }
            }
        }
        guard.last_refresh_ms = unix_ms();
        guard.refresh_seq = guard.refresh_seq.wrapping_add(1);
        Ok(())
    }

    fn rpc_snapshot(&self) -> Result<Value> {
        let approvals_path = self.approvals_path();
        let open_approvals = Approvals::load(&approvals_path).open_asks(unix_ms()).len();

        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut machines = Vec::with_capacity(guard.machines.len());
        let mut all_sessions = Vec::new();
        for m in &guard.machines {
            let live_count = m.sessions.iter().filter(|s| !s.dead).count();
            let working_count = m.sessions.iter().filter(|s| !s.dead && s.working).count();
            let attention_count = m
                .sessions
                .iter()
                .filter(|s| !s.dead && s.needs_attention)
                .count();
            let runtimes: Vec<&str> = m
                .probe
                .available()
                .into_iter()
                .map(AgentKind::as_str)
                .collect();
            machines.push(json!({
                "id": m.target.id,
                "label": m.target.label,
                "enabled": m.enabled,
                "state": match m.state {
                    ConnectionState::Disabled => "disabled",
                    ConnectionState::Scanning => "scanning",
                    ConnectionState::Online => "online",
                    ConnectionState::Offline => "offline",
                },
                "runtimes": runtimes,
                "error": m.error,
                "live_count": live_count,
                "working_count": working_count,
                "attention_count": attention_count,
            }));
            for s in &m.sessions {
                all_sessions.push(s.clone());
            }
        }

        // Order sessions following AGENTS.md: Temporal sessions first, then
        // folders and sessions sorted most-recently-used first (by `used_at`,
        // falling back to `created_at`).
        let mut folder_rank: HashMap<(String, String), u64> = HashMap::new();
        for s in &all_sessions {
            if s.dead || is_temporary_session_id(&s.id) {
                continue;
            }
            let ts = s.used_at.unwrap_or(s.created_at);
            let entry = folder_rank
                .entry((s.target_id.clone(), s.path.clone()))
                .or_insert(0);
            if ts > *entry {
                *entry = ts;
            }
        }
        all_sessions.sort_by(|a, b| {
            let a_temp = is_temporary_session_id(&a.id);
            let b_temp = is_temporary_session_id(&b.id);
            a.dead
                .cmp(&b.dead)
                .then_with(|| b_temp.cmp(&a_temp))
                .then_with(|| {
                    let fa = folder_rank
                        .get(&(a.target_id.clone(), a.path.clone()))
                        .copied()
                        .unwrap_or(0);
                    let fb = folder_rank
                        .get(&(b.target_id.clone(), b.path.clone()))
                        .copied()
                        .unwrap_or(0);
                    fb.cmp(&fa)
                })
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| {
                    let ta = a.used_at.unwrap_or(a.created_at);
                    let tb = b.used_at.unwrap_or(b.created_at);
                    tb.cmp(&ta)
                })
                .then_with(|| a.id.cmp(&b.id))
        });

        let attention_count = all_sessions
            .iter()
            .filter(|s| !s.dead && s.needs_attention)
            .count();

        let sessions_json: Vec<Value> = all_sessions
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "target_id": s.target_id,
                    "kind": s.kind.as_str(),
                    "path": s.path,
                    "label": s.display_label(),
                    "raw_label": s.label,
                    "title": s.title,
                    "recap": s.recap,
                    "created_at": s.created_at,
                    "used_at": s.used_at,
                    "archived_at": s.archived_at,
                    "dead": s.dead,
                    "working": s.working,
                    "needs_attention": s.needs_attention,
                    "attention_reason": s.attention_reason,
                    "parent": s.parent,
                    "profile": s.profile,
                    "profile_auto": s.profile_auto,
                    "thread": s.thread,
                    "temporary": is_temporary_session_id(&s.id),
                    "daemon": is_daemon_session_id(&s.id),
                })
            })
            .collect();

        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "hostname": own_machine_name(),
            "last_refresh_ms": guard.last_refresh_ms,
            "refresh_seq": guard.refresh_seq,
            "attention_count": attention_count,
            "approvals_count": open_approvals,
            "machines": machines,
            "sessions": sessions_json,
        }))
    }

    fn rpc_machine_toggle(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let desired = params.get("enabled").and_then(Value::as_bool);
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&idx) = guard.machine_index.get(&target_id) else {
                bail!("unknown machine '{target_id}'");
            };
            let next = desired.unwrap_or(!guard.machines[idx].enabled);
            guard.machines[idx].enabled = next;
            if next {
                guard.state.enabled_hosts.insert(target_id.clone());
                guard.machines[idx].state = ConnectionState::Scanning;
                guard.machines[idx].error = None;
            } else {
                guard.state.enabled_hosts.remove(&target_id);
                guard.machines[idx].state = ConnectionState::Disabled;
                guard.machines[idx].sessions.clear();
                guard.machines[idx].error = None;
            }
            let state_path = guard.state_path.clone();
            guard.state.save(&state_path)?;
        }
        self.trigger_refresh();
        self.rpc_snapshot()
    }

    fn rpc_agent_launch(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let kind_str = req_str(params, "kind")?;
        let kind = parse_agent_kind(&kind_str)?;
        let temporary = params
            .get("temporary")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let raw_path = params
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let path = if raw_path.is_empty() {
            self.runtime
                .remote_home(&target)
                .unwrap_or_else(|_| "/tmp".into())
        } else {
            raw_path
        };
        let label = params
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let profile = if kind == AgentKind::Agy {
            params
                .get("profile")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        } else {
            None
        };
        let resume_id = params
            .get("resume_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let revive = params
            .get("revive")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        let (command, environment, config) = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.config.command_for(&target.id, kind).clone(),
                guard.config.environment_for(&target.id).unwrap_or_default(),
                guard.config.clone(),
            )
        };
        let is_resume = revive.is_some() || resume_id.is_some();
        let request = LaunchRequest {
            target: target.clone(),
            kind,
            path,
            label,
            temporary,
            resume_id,
            revive,
            initial_prompt: None,
            parent: None,
            powers: None,
            profile,
        };
        if is_resume {
            let outcome = self.runtime.launch_and_resume_subagents(
                &request,
                &command,
                &environment,
                |k| config.command_for(&target.id, k).clone(),
            )?;
            let _ = self.refresh_single_target(&target.id);
            Ok(json!({
                "session_id": outcome.session_id,
                "target_id": target.id,
                "resumed_subagents": outcome.subagents.resumed,
                "subagent_failures": outcome.subagents.failures,
            }))
        } else {
            let session_id = self.runtime.launch(&request, &command, &environment)?;
            let _ = self.refresh_single_target(&target.id);
            Ok(json!({ "session_id": session_id, "target_id": target.id }))
        }
    }

    fn rpc_agent_resume_subagents(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let session_id = req_str(params, "session_id")?;
        let (environment, config) = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.config.environment_for(&target.id).unwrap_or_default(),
                guard.config.clone(),
            )
        };
        let summary = self
            .runtime
            .resume_subagents(&target, &session_id, &environment, |k| {
                config.command_for(&target.id, k).clone()
            })?;
        let _ = self.refresh_single_target(&target.id);
        Ok(json!({
            "target_id": target.id,
            "session_id": session_id,
            "resumed_subagents": summary.resumed,
            "subagent_failures": summary.failures,
        }))
    }

    fn rpc_agent_resumes(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let kind = parse_agent_kind(&req_str(params, "kind")?)?;
        let path = req_str(params, "path")?;
        let candidates = self.runtime.scan_resumes(&target, kind, &path)?;
        let list: Vec<Value> = candidates
            .into_iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "kind": c.kind.as_str(),
                    "updated_at": c.updated_at,
                    "summary": c.summary(),
                    "recap": c.recap,
                    "first_message": c.first_message,
                    "last_message": c.last_message,
                })
            })
            .collect();
        Ok(json!({ "candidates": list }))
    }

    fn rpc_agent_archive(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let session_id = req_str(params, "session_id")?;
        let permanent = params
            .get("permanent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if permanent {
            self.runtime.kill(&target, &session_id)?;
        } else {
            self.runtime.archive(&target, &session_id)?;
        }
        let _ = self.refresh_single_target(&target.id);
        Ok(json!({ "ok": true }))
    }

    fn rpc_agent_rename(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let session_id = req_str(params, "session_id")?;
        let label = params
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        self.runtime.set_label(&target, &session_id, label)?;
        let _ = self.refresh_single_target(&target.id);
        Ok(json!({ "ok": true }))
    }

    fn rpc_agent_send_input(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let session_id = req_str(params, "session_id")?;
        let text = req_str(params, "text")?;
        let submit = params
            .get("submit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !text.is_empty() {
            self.runtime
                .send_input(&target, &session_id, text.as_bytes())?;
        }
        if submit {
            thread::sleep(Duration::from_millis(60));
            self.runtime.send_input(&target, &session_id, b"\r")?;
        }
        Ok(json!({ "ok": true }))
    }

    fn rpc_agent_screen(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let session_id = req_str(params, "session_id")?;
        let lines = params
            .get("lines")
            .and_then(Value::as_u64)
            .unwrap_or(120)
            .clamp(20, 2000) as usize;
        let text = self.runtime.capture(&target, &session_id, lines)?;
        Ok(json!({ "text": text }))
    }

    fn rpc_agent_search(&self, params: &Value) -> Result<Value> {
        let query = req_str(params, "query")?;
        if query.trim().is_empty() {
            return Ok(json!({ "results": [] }));
        }
        let targets: Vec<Target> = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .machines
                .iter()
                .filter(|m| m.enabled && m.state == ConnectionState::Online)
                .map(|m| m.target.clone())
                .collect()
        };
        let mut results = Vec::new();
        for target in targets {
            if let Ok(sweep) = self.runtime.search_history_all(&target, &query, 12, false) {
                for hit in sweep.hits {
                    for m in hit.matches.into_iter().take(2) {
                        results.push(json!({
                            "target_id": target.id,
                            "session_id": hit.session_id,
                            "label": hit.label,
                            "line_number": m.line_number,
                            "snippet": m.text,
                        }));
                    }
                }
            }
        }
        Ok(json!({ "results": results }))
    }

    fn rpc_profiles(&self, params: &Value, op: ProfileOperation) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let list = self.runtime.profiles(&target, &op)?;
        if let ProfileOperation::Rename { from, to } = &op
            && from != to
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(machine) = guard.machines.iter_mut().find(|m| m.target.id == target.id) {
                for session in &mut machine.sessions {
                    if session.profile.as_deref() == Some(from.as_str()) {
                        session.profile = Some(to.clone());
                    }
                }
            }
        }
        let mut live_counts = HashMap::new();
        {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(machine) = guard.machines.iter().find(|m| m.target.id == target.id) {
                for session in &machine.sessions {
                    if !session.dead && session.kind == AgentKind::Agy {
                        let name = crate::profiles::display(session.profile.as_deref()).to_string();
                        *live_counts.entry(name).or_insert(0usize) += 1;
                    }
                }
            }
        }
        let can_lb = crate::profiles::can_load_balance(&list);
        let auto_active = crate::profiles::machine_active_is_auto(&list);
        let recommended = if can_lb {
            crate::profiles::recommended_load_balance(&list, &live_counts).map(|p| {
                json!({
                    "name": p.name,
                    "summary": p.usage.as_ref().and_then(crate::profiles::ProfileUsage::detailed_summary),
                    "effective_pct": p.usage.as_ref().and_then(crate::profiles::ProfileUsage::effective_remaining_pct),
                })
            })
        } else {
            None
        };
        Ok(json!({
            "profiles": list,
            "can_load_balance": can_lb,
            "auto_active": auto_active,
            "recommended": recommended,
        }))
    }

    fn rpc_profiles_switch(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let session_id = req_str(params, "session_id")?;
        let profile = req_str(params, "profile")?;

        let session = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .machines
                .iter()
                .find(|m| m.target.id == target.id)
                .and_then(|m| m.sessions.iter().find(|s| s.id == session_id))
                .cloned()
                .context("session not found")?
        };
        if session.parent.is_some() {
            bail!(
                "cannot switch subagent '{}' independently — switch its main agent instead \
                 (subagents follow automatically)",
                session.display_label()
            );
        }
        let switching_to_auto = crate::profiles::is_auto(Some(&profile));
        let target_norm = crate::profiles::normalize(Some(&profile));
        let root_in_target = !switching_to_auto
            && crate::profiles::normalize(session.profile.as_deref()) == target_norm;
        if !switching_to_auto && !root_in_target && session.thread.is_none() {
            bail!("session has not recorded its conversation yet; send a message first");
        }
        let (command, environment) = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.config.command_for(&target.id, AgentKind::Agy).clone(),
                guard.config.environment_for(&target.id).unwrap_or_default(),
            )
        };
        let request = LaunchRequest {
            target: target.clone(),
            kind: AgentKind::Agy,
            path: session.path,
            label: String::new(),
            temporary: false,
            resume_id: session.thread,
            revive: Some(session_id),
            initial_prompt: None,
            parent: None,
            powers: None,
            profile: Some(profile),
        };
        let new_id = self
            .runtime
            .switch_profile(&request, &command, &environment)?;
        let _ = self.refresh_single_target(&target.id);
        Ok(json!({ "session_id": new_id }))
    }

    fn rpc_files_list(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let raw_path = params
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let path = if raw_path.is_empty() {
            self.runtime.remote_home(&target)?
        } else {
            raw_path.to_string()
        };
        let listing = self.runtime.list_files(&target, &path)?;
        let entries: Vec<Value> = listing
            .entries
            .into_iter()
            .map(|e| {
                json!({
                    "name": e.name,
                    "path": e.path,
                    "kind": match e.kind {
                        FileEntryKind::Directory => "dir",
                        FileEntryKind::File => "file",
                        FileEntryKind::Symlink => "symlink",
                        FileEntryKind::Other => "other",
                    },
                    "symlink": e.symlink,
                    "size": e.size,
                })
            })
            .collect();
        Ok(json!({
            "path": listing.path,
            "entries": entries,
        }))
    }

    fn rpc_files_dirs(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let raw_path = params
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let path = if raw_path.is_empty() {
            self.runtime.remote_home(&target)?
        } else {
            raw_path.to_string()
        };
        let listing = self.runtime.list_directory(&target, &path)?;
        Ok(json!({
            "path": listing.path,
            "directories": listing.directories,
        }))
    }

    fn rpc_files_search(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let root = req_str(params, "path")?;
        let pattern = req_str(params, "pattern")?;
        let listing = self.runtime.search_files(&target, &root, &pattern)?;
        let entries: Vec<Value> = listing
            .entries
            .into_iter()
            .map(|e| {
                json!({
                    "name": e.name,
                    "path": e.path,
                    "kind": match e.kind {
                        FileEntryKind::Directory => "dir",
                        FileEntryKind::File => "file",
                        FileEntryKind::Symlink => "symlink",
                        FileEntryKind::Other => "other",
                    },
                    "symlink": e.symlink,
                    "size": e.size,
                })
            })
            .collect();
        Ok(json!({
            "path": listing.path,
            "entries": entries,
            "truncated": listing.truncated,
        }))
    }

    fn rpc_files_preview(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let path = req_str(params, "path")?;
        let preview = self.runtime.preview_file(&target, &path)?;
        let kind_str = preview.kind.to_string();
        // If it's an image small enough, fetch raw bytes over the encrypted
        // channel so the mobile browser renders crisp native <img> previews!
        let image_data_url = if preview.kind == FilePreviewKind::Image
            && preview.size <= (MAX_DOWNLOAD_BYTES as u64)
        {
            self.read_file_bytes(&target, &path)
                .ok()
                .map(|bytes| format!("data:{};base64,{}", preview.mime, b64std_encode(&bytes)))
        } else {
            None
        };
        Ok(json!({
            "path": preview.path,
            "mime": preview.mime,
            "kind": kind_str,
            "size": preview.size,
            "content": preview.content,
            "truncated": preview.truncated,
            "image_data_url": image_data_url,
        }))
    }

    fn rpc_files_download(&self, params: &Value) -> Result<Value> {
        let target_id = req_str(params, "target")?;
        let target = self.enabled_target(&target_id)?;
        let path = req_str(params, "path")?;
        let bytes = self.read_file_bytes(&target, &path)?;
        let filename = path
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("download")
            .to_string();
        Ok(json!({
            "filename": filename,
            "size": bytes.len(),
            "data_b64": b64std_encode(&bytes),
        }))
    }

    fn read_file_bytes(&self, target: &Target, path: &str) -> Result<Vec<u8>> {
        let preview = self.runtime.preview_file(target, path)?;
        if preview.size as usize > MAX_DOWNLOAD_BYTES {
            bail!(
                "file is {} bytes (web download limit is {} MiB)",
                preview.size,
                MAX_DOWNLOAD_BYTES / (1024 * 1024)
            );
        }
        let stamp = unix_ms();
        let tmp_dir =
            std::env::temp_dir().join(format!("muxloom-web-dl-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&tmp_dir)?;
        let res = self.runtime.download_file(target, path, &tmp_dir);
        let bytes = match res {
            Ok(local_path) => std::fs::read(&local_path)
                .with_context(|| format!("failed to read downloaded {}", local_path.display())),
            Err(err) => Err(err),
        };
        let _ = std::fs::remove_dir_all(&tmp_dir);
        bytes
    }

    fn rpc_board_list(&self, params: &Value) -> Result<Value> {
        let scope = params
            .get("scope")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all")
            .map(String::from);
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .clamp(1, 200) as usize;

        let filter = TalkFilter {
            scope,
            query,
            limit,
            ..TalkFilter::default()
        };
        let target = Target::local();
        let page = self.runtime.bridge_pool().talk_read(&target, filter)?;
        let messages: Vec<Value> = page
            .messages
            .into_iter()
            .map(|m| {
                let (scope_name, scope_detail) = match &m.scope {
                    TalkScope::Global => ("global", String::new()),
                    TalkScope::Machine { machine } => ("machine", machine.clone()),
                    TalkScope::Path { machine, path } => ("folder", format!("{machine}:{path}")),
                    TalkScope::Task {
                        machine,
                        root_session,
                    } => ("thread", format!("{machine}/{root_session}")),
                };
                let author_name = if m.author.voice.human {
                    m.author.voice.label.clone().unwrap_or_else(|| "You".into())
                } else {
                    m.author.voice.name()
                };
                json!({
                    "id": m.id,
                    "ts_ms": m.ts,
                    "scope": scope_name,
                    "scope_detail": scope_detail,
                    "author": author_name,
                    "author_machine": m.author.machine,
                    "voice": if m.author.voice.human { "human" } else { "agent" },
                    "text": m.text,
                })
            })
            .collect();
        Ok(json!({ "messages": messages }))
    }

    fn rpc_board_post(&self, params: &Value) -> Result<Value> {
        let text = req_str(params, "text")?;
        if text.trim().is_empty() {
            bail!("note text cannot be empty");
        }
        let scope_kind = params
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("global");
        let machine = params
            .get("machine")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(own_machine_name())
            .to_string();
        let scope = match scope_kind {
            "machine" => TalkScope::Machine { machine },
            "folder" | "path" => TalkScope::Path {
                machine,
                path: req_str(params, "path")?,
            },
            _ => TalkScope::Global,
        };
        let draft = TalkDraft {
            scope,
            author: TalkAuthor {
                machine: own_machine_name().to_string(),
                machine_label: own_machine_name().to_string(),
                voice: TalkVoice {
                    session_id: None,
                    label: Some("Web".into()),
                    kind: None,
                    human: true,
                    channel: None,
                    channel_quote: None,
                },
            },
            kind: TalkKind::Note,
            to: None,
            reply_to: None,
            text,
        };
        let posted = self
            .runtime
            .bridge_pool()
            .talk_post(&Target::local(), draft)?;
        Ok(json!({ "id": posted.id }))
    }

    fn rpc_approvals_list(&self) -> Result<Value> {
        let path = self.approvals_path();
        let ledger = Approvals::load(&path);
        let asks: Vec<Value> = ledger
            .open_asks(unix_ms())
            .into_iter()
            .map(|(id, p)| {
                json!({
                    "id": id,
                    "session": p.session,
                    "machine": p.machine,
                    "origin": p.origin,
                    "tool": p.tool,
                    "ask": p.ask,
                    "detail": p.detail,
                    "asker": p.asker,
                    "at_ms": p.at_ms,
                })
            })
            .collect();
        Ok(json!({ "approvals": asks }))
    }

    fn rpc_approvals_decide(&self, params: &Value) -> Result<Value> {
        let id = req_str(params, "id")?;
        let verdict_str = req_str(params, "verdict")?;
        let verdict = match verdict_str.as_str() {
            "once" | "yes" => Verdict::Yes,
            "always" => Verdict::Always,
            "deny" | "no" => Verdict::No,
            _ => bail!("invalid verdict '{verdict_str}'"),
        };
        let path = self.approvals_path();
        let now = unix_ms();
        let decided = Approvals::update(&path, |ledger| {
            let Some(pending) = ledger.take(&id) else {
                return (None, false);
            };
            match verdict {
                Verdict::Yes => {
                    ledger.grant_once(&pending.session, &pending.machine, &pending.tool);
                }
                Verdict::Always => {
                    ledger.grant_once(&pending.session, &pending.machine, &pending.tool);
                    if crate::permissions::approval_may_stand(&pending.tool) {
                        ledger.remember(&pending.session, &pending.machine, &pending.tool);
                    }
                }
                Verdict::No => {}
            }
            ledger.record_settled(&id, &pending.tool, verdict, now);
            (Some(pending), true)
        })?;
        let Some(pending) = decided else {
            bail!("approval '{id}' was already answered or expired");
        };
        Ok(json!({
            "ok": true,
            "id": id,
            "tool": pending.tool,
            "verdict": verdict_str,
        }))
    }

    // -----------------------------------------------------------------------
    // Live encrypted WebSocket terminal streaming
    // -----------------------------------------------------------------------

    pub fn serve_terminal_ws(&self, mut ws: EncryptedWs) {
        let _ = ws.set_read_timeout(Some(Duration::from_millis(25)));
        let mut terminal: Option<TerminalSession> = None;
        let mut attached_target: Option<Target> = None;
        let mut attached_session_id: Option<String> = None;
        let mut last_rows: Vec<Value> = Vec::new();
        let mut last_cols: u16 = 0;
        let mut last_cursor: (u16, u16, bool) = (0, 0, false);
        let mut last_scrollback: usize = 0;
        let mut last_offset: usize = 0;
        let mut last_alt = false;
        let mut last_mouse = false;
        let mut last_push = Instant::now() - Duration::from_secs(1);

        while !self.shutdown.load(Ordering::Relaxed) {
            match ws.recv_json() {
                Ok(WsRead::Message(msg)) => {
                    let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "ping" => {
                            if ws
                                .send_json(&json!({ "type": "pong", "t": unix_ms() }))
                                .is_err()
                            {
                                break;
                            }
                        }
                        "attach" => {
                            let target_id = msg
                                .get("target")
                                .and_then(Value::as_str)
                                .unwrap_or(LOCAL_TARGET_ID);
                            let session_id =
                                msg.get("session_id").and_then(Value::as_str).unwrap_or("");
                            let cols = msg
                                .get("cols")
                                .and_then(Value::as_u64)
                                .unwrap_or(60)
                                .clamp(20, 240) as u16;
                            let rows = msg
                                .get("rows")
                                .and_then(Value::as_u64)
                                .unwrap_or(28)
                                .clamp(5, 120) as u16;
                            terminal = None;
                            last_rows.clear();
                            match self.enabled_target(target_id).and_then(|target| {
                                let sess = TerminalSession::attach_daemon(
                                    self.runtime.bridge_pool(),
                                    &target,
                                    session_id,
                                    cols,
                                    rows,
                                )?;
                                Ok((target, sess))
                            }) {
                                Ok((target, sess)) => {
                                    attached_target = Some(target);
                                    attached_session_id = Some(session_id.to_string());
                                    terminal = Some(sess);
                                    let _ = ws.send_json(&json!({
                                        "type": "attached",
                                        "target": target_id,
                                        "session_id": session_id,
                                        "cols": cols,
                                        "rows": rows,
                                    }));
                                }
                                Err(err) => {
                                    let _ = ws.send_json(&json!({
                                        "type": "error",
                                        "message": err.to_string(),
                                    }));
                                }
                            }
                        }
                        "input" => {
                            if let Some(term) = terminal.as_mut()
                                && let Some(data) = msg.get("data").and_then(Value::as_str)
                            {
                                let _ = term.write_raw(data.as_bytes());
                            }
                        }
                        "paste" => {
                            if let Some(term) = terminal.as_mut()
                                && let Some(text) = msg.get("text").and_then(Value::as_str)
                            {
                                let _ = term.write_paste(text);
                            }
                        }
                        "submit" => {
                            if let Some(term) = terminal.as_mut() {
                                let text =
                                    msg.get("text").and_then(Value::as_str).unwrap_or_default();
                                if !text.is_empty() {
                                    let _ = term.write_paste(text);
                                    std::thread::sleep(Duration::from_millis(50));
                                }
                                let _ = term
                                    .write_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                            }
                        }
                        "key" => {
                            if let Some(term) = terminal.as_mut()
                                && let Some(name) = msg.get("key").and_then(Value::as_str)
                                && let Some(ke) = parse_web_key(name)
                            {
                                let _ = term.write_key(ke);
                            }
                        }
                        "resize" => {
                            if let Some(term) = terminal.as_mut() {
                                let cols =
                                    msg.get("cols")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(60)
                                        .clamp(20, 240) as u16;
                                let rows =
                                    msg.get("rows")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(28)
                                        .clamp(5, 120) as u16;
                                let _ = term.resize(cols, rows);
                                last_rows.clear();
                            }
                        }
                        "scroll" => {
                            if let Some(term) = terminal.as_mut() {
                                let offset =
                                    msg.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                                let max_sb = term.max_scrollback();
                                term.set_scrollback(offset.min(max_sb));
                                last_rows.clear();
                            }
                        }
                        "wheel" => {
                            if let Some(term) = terminal.as_mut() {
                                let up = msg.get("up").and_then(Value::as_bool).unwrap_or(true);
                                let lines =
                                    msg.get("lines")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(3)
                                        .clamp(1, 20) as usize;
                                let (rows, cols) = term.screen().size();
                                let col = msg
                                    .get("col")
                                    .and_then(Value::as_u64)
                                    .map(|c| c.min(u64::from(cols.saturating_sub(1))) as u16)
                                    .unwrap_or(cols / 2);
                                let row = msg
                                    .get("row")
                                    .and_then(Value::as_u64)
                                    .map(|r| r.min(u64::from(rows.saturating_sub(1))) as u16)
                                    .unwrap_or(rows / 2);
                                let event = crossterm::event::MouseEvent {
                                    kind: if up {
                                        crossterm::event::MouseEventKind::ScrollUp
                                    } else {
                                        crossterm::event::MouseEventKind::ScrollDown
                                    },
                                    column: col,
                                    row,
                                    modifiers: KeyModifiers::NONE,
                                };
                                match term.write_mouse(event, col, row) {
                                    Ok(true) => {
                                        for _ in 1..lines {
                                            if term.write_mouse(event, col, row).is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    Ok(false)
                                        if term.screen().alternate_screen()
                                            && term.alternate_scroll_mode() =>
                                    {
                                        let code = if up { KeyCode::Up } else { KeyCode::Down };
                                        for _ in 0..lines {
                                            let _ = term
                                                .write_key(KeyEvent::new(code, KeyModifiers::NONE));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        "refresh" => {
                            if let Some(term) = terminal.as_mut() {
                                let _ = term.refresh();
                                last_rows.clear();
                            }
                        }
                        "history" => {
                            // Fetch rendered history page from daemon when scrolling past
                            // the attached emulator's local scrollback buffer.
                            if let (Some(target), Some(sid)) =
                                (attached_target.as_ref(), attached_session_id.as_deref())
                            {
                                let (term_rows, term_cols) = terminal
                                    .as_ref()
                                    .map(|t| t.screen().size())
                                    .unwrap_or((28, 80));
                                let offset =
                                    msg.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                                let lines = msg
                                    .get("lines")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(u64::from(term_rows.max(24)))
                                    .clamp(5, 2000)
                                    as usize;
                                let view_rows =
                                    lines.min(usize::from(term_rows.max(8))).max(5) as u16;
                                match self.runtime.capture_page(
                                    target,
                                    sid,
                                    offset,
                                    lines.max(usize::from(view_rows) + 32),
                                    term_cols,
                                    term_rows,
                                ) {
                                    Ok(page) => {
                                        let oldest = page.oldest_offset();
                                        let actual_offset = oldest
                                            .map_or(offset, |max_off| offset.min(max_off))
                                            .max(page.offset_from_bottom);
                                        let (rows, plain_text) = serialize_rendered_history_page(
                                            &page.text,
                                            page.offset_from_bottom,
                                            actual_offset,
                                            view_rows,
                                            (page.pane_width as u16).max(term_cols).max(20),
                                        );
                                        let _ = ws.send_json(&json!({
                                            "type": "history",
                                            "text": plain_text,
                                            "rows": rows,
                                            "offset": actual_offset,
                                            "oldest": oldest,
                                            "more_history": page.more_history,
                                        }));
                                    }
                                    Err(err) => {
                                        let _ = ws.send_json(&json!({
                                            "type": "error",
                                            "message": err.to_string(),
                                        }));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Ok(WsRead::Timeout) => {}
                Ok(WsRead::Closed) => break,
                Err(_) => break,
            }

            if let Some(term) = terminal.as_mut() {
                let changed = term.drain();
                if term.is_closed() {
                    let _ = ws.send_json(&json!({ "type": "closed" }));
                    terminal = None;
                    continue;
                }
                let force_full = last_rows.is_empty();
                let due = last_push.elapsed() >= Duration::from_millis(30);
                if force_full || (changed && due) {
                    let frame = serialize_terminal_frame(term);
                    let max_sb = term.max_scrollback();
                    let offset = term.scrollback();
                    let alt = term.screen().alternate_screen();
                    let mouse =
                        term.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None;
                    let cursor = frame.cursor;

                    let shape_changed =
                        frame.cols != last_cols || frame.rows.len() != last_rows.len();
                    let meta_changed = force_full
                        || shape_changed
                        || cursor != last_cursor
                        || max_sb != last_scrollback
                        || offset != last_offset
                        || alt != last_alt
                        || mouse != last_mouse;

                    if force_full || shape_changed {
                        let msg = json!({
                            "type": "frame",
                            "full": true,
                            "rows": frame.rows,
                            "cols": frame.cols,
                            "cursor": { "x": cursor.0, "y": cursor.1, "v": cursor.2 },
                            "scrollback": max_sb,
                            "offset": offset,
                            "alt": alt,
                            "mouse": mouse,
                        });
                        if ws.send_json(&msg).is_err() {
                            break;
                        }
                        last_rows = frame.rows;
                        last_cols = frame.cols;
                    } else {
                        let mut patches = BTreeMap::new();
                        for (idx, row) in frame.rows.iter().enumerate() {
                            if last_rows.get(idx) != Some(row) {
                                patches.insert(idx.to_string(), row.clone());
                            }
                        }
                        if !patches.is_empty() || meta_changed {
                            let msg = json!({
                                "type": "frame",
                                "full": false,
                                "patches": patches,
                                "cols": frame.cols,
                                "cursor": { "x": cursor.0, "y": cursor.1, "v": cursor.2 },
                                "scrollback": max_sb,
                                "offset": offset,
                                "alt": alt,
                                "mouse": mouse,
                            });
                            if ws.send_json(&msg).is_err() {
                                break;
                            }
                            last_rows = frame.rows;
                        }
                    }
                    last_cursor = cursor;
                    last_scrollback = max_sb;
                    last_offset = offset;
                    last_alt = alt;
                    last_mouse = mouse;
                    last_push = Instant::now();
                }
            }
        }
        ws.send_close();
    }
}

struct SerializedFrame {
    cols: u16,
    rows: Vec<Value>,
    cursor: (u16, u16, bool),
}

/// Serialize `TerminalSession` screen cells into compact styled span arrays
/// matching `ui::render_vt_screen` (including truecolor RGB, 256-color, bold,
/// dim, italic, underline, strikethrough, inverse, and ZWJ grapheme overrides).
fn serialize_terminal_frame(term: &TerminalSession) -> SerializedFrame {
    let screen = term.screen();
    let extras = term.inline();
    let (_, col_count) = screen.size();
    let scrollback = screen.scrollback();
    let (cy, cx) = screen.cursor_position();
    let cursor_visible = !screen.hide_cursor() && scrollback == 0;
    let cursor = (cx.min(col_count.saturating_sub(1)), cy, cursor_visible);
    let rows = serialize_screen_rows(screen, extras, scrollback);

    SerializedFrame {
        cols: col_count,
        rows,
        cursor,
    }
}

fn serialize_rendered_history_page(
    ansi_text: &str,
    page_offset: usize,
    desired_offset: usize,
    viewport_rows: u16,
    pane_width: u16,
) -> (Vec<Value>, String) {
    let cleaned = crate::app::sanitize_terminal_text(ansi_text);
    let all_lines: Vec<&str> = cleaned.lines().collect();
    let delta = desired_offset.saturating_sub(page_offset);
    let end = all_lines.len().saturating_sub(delta);
    let start = end.saturating_sub(usize::from(viewport_rows.max(1)));
    let slice = &all_lines[start..end];
    if slice.is_empty() {
        return (Vec::new(), String::new());
    }
    let height = (slice.len().min(usize::from(u16::MAX)) as u16).max(1);
    let width = pane_width.clamp(20, crate::terminal_session::REPLAY_COLUMNS_LIMIT);
    let mut parser = vt100::Parser::new(height, width, 0);
    let mut inline = crate::terminal_session::InlineScrollback::default();
    for (idx, line) in slice.iter().enumerate() {
        if idx > 0 {
            inline.process(&mut parser, b"\r\n");
        }
        inline.process(&mut parser, line.as_bytes());
        inline.process(&mut parser, b"\x1b[m");
    }
    let rows = serialize_screen_rows(parser.screen(), &inline, 0);
    let plain = parser.screen().contents();
    (rows, plain)
}

fn serialize_screen_rows(
    screen: &vt100::Screen,
    extras: &crate::terminal_session::InlineScrollback,
    scrollback: usize,
) -> Vec<Value> {
    let (row_count, col_count) = screen.size();
    let mut rows = Vec::with_capacity(row_count as usize);
    for r in 0..row_count {
        let mut spans: Vec<Value> = Vec::new();
        let mut cur_text = String::new();
        let mut cur_style: Option<(String, String, u8)> = None;
        let mut skip_next = false;

        for c in 0..col_count {
            if skip_next {
                skip_next = false;
                continue;
            }
            let Some(cell) = screen.cell(r, c) else {
                continue;
            };
            let extra = extras.extra_attrs(scrollback, r, c);
            let fg = encode_vt_color(cell.fgcolor());
            let bg = encode_vt_color(cell.bgcolor());
            let mut flags = 0u8;
            if cell.bold() {
                flags |= 1;
            }
            if cell.italic() {
                flags |= 2;
            }
            if cell.underline() {
                flags |= 4;
            }
            if cell.inverse() {
                flags |= 8;
            }
            if (extra & EXTRA_DIM) != 0 {
                flags |= 16;
            }
            if (extra & EXTRA_STRIKE) != 0 {
                flags |= 32;
            }

            let symbol: String = if cell.is_wide_continuation() {
                " ".into()
            } else {
                let raw = extras
                    .grapheme_override(scrollback, r, c)
                    .map(String::from)
                    .unwrap_or_else(|| cell.contents());
                if raw.is_empty() {
                    " ".into()
                } else {
                    if cell.is_wide() || UnicodeWidthStr::width(raw.as_str()) > 1 {
                        skip_next = true;
                    }
                    raw
                }
            };

            let style = (fg, bg, flags);
            if cur_style.as_ref() == Some(&style) {
                cur_text.push_str(&symbol);
            } else {
                if let Some((pfg, pbg, pflags)) = cur_style.take()
                    && !cur_text.is_empty()
                {
                    spans.push(compact_span(&cur_text, &pfg, &pbg, pflags));
                }
                cur_text.clear();
                cur_text.push_str(&symbol);
                cur_style = Some(style);
            }
        }
        if let Some((pfg, pbg, pflags)) = cur_style
            && !cur_text.is_empty()
        {
            // Trim trailing unstyled spaces to keep frames ultra compact.
            if pfg.is_empty() && pbg.is_empty() && pflags == 0 {
                let trimmed = cur_text.trim_end_matches(' ');
                if !trimmed.is_empty() {
                    spans.push(compact_span(trimmed, "", "", 0));
                }
            } else {
                spans.push(compact_span(&cur_text, &pfg, &pbg, pflags));
            }
        }
        rows.push(Value::Array(spans));
    }
    rows
}

fn compact_span(text: &str, fg: &str, bg: &str, flags: u8) -> Value {
    if fg.is_empty() && bg.is_empty() && flags == 0 {
        Value::String(text.to_string())
    } else {
        json!([text, fg, bg, flags])
    }
}

fn encode_vt_color(color: vt100::Color) -> String {
    match color {
        vt100::Color::Default => String::new(),
        vt100::Color::Idx(idx) => format!("i{idx}"),
        vt100::Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
    }
}

fn parse_web_key(name: &str) -> Option<KeyEvent> {
    let (code, mods) = match name {
        "Escape" | "Esc" => (KeyCode::Esc, KeyModifiers::NONE),
        "Tab" => (KeyCode::Tab, KeyModifiers::NONE),
        "BackTab" | "S-Tab" => (KeyCode::BackTab, KeyModifiers::SHIFT),
        "Enter" => (KeyCode::Enter, KeyModifiers::NONE),
        "Backspace" => (KeyCode::Backspace, KeyModifiers::NONE),
        "Delete" => (KeyCode::Delete, KeyModifiers::NONE),
        "ArrowUp" | "Up" => (KeyCode::Up, KeyModifiers::NONE),
        "ArrowDown" | "Down" => (KeyCode::Down, KeyModifiers::NONE),
        "ArrowLeft" | "Left" => (KeyCode::Left, KeyModifiers::NONE),
        "ArrowRight" | "Right" => (KeyCode::Right, KeyModifiers::NONE),
        "PageUp" => (KeyCode::PageUp, KeyModifiers::NONE),
        "PageDown" => (KeyCode::PageDown, KeyModifiers::NONE),
        "Home" => (KeyCode::Home, KeyModifiers::NONE),
        "End" => (KeyCode::End, KeyModifiers::NONE),
        "Space" => (KeyCode::Char(' '), KeyModifiers::NONE),
        "CtrlC" => (KeyCode::Char('c'), KeyModifiers::CONTROL),
        "CtrlD" => (KeyCode::Char('d'), KeyModifiers::CONTROL),
        "CtrlZ" => (KeyCode::Char('z'), KeyModifiers::CONTROL),
        "CtrlL" => (KeyCode::Char('l'), KeyModifiers::CONTROL),
        "CtrlA" => (KeyCode::Char('a'), KeyModifiers::CONTROL),
        "CtrlE" => (KeyCode::Char('e'), KeyModifiers::CONTROL),
        "CtrlU" => (KeyCode::Char('u'), KeyModifiers::CONTROL),
        "CtrlW" => (KeyCode::Char('w'), KeyModifiers::CONTROL),
        _ => return None,
    };
    Some(KeyEvent::new(code, mods))
}

fn parse_agent_kind(s: &str) -> Result<AgentKind> {
    match s.trim().to_ascii_lowercase().as_str() {
        "codex" => Ok(AgentKind::Codex),
        "claude" => Ok(AgentKind::Claude),
        "opencode" => Ok(AgentKind::OpenCode),
        "pi" => Ok(AgentKind::Pi),
        "agy" => Ok(AgentKind::Agy),
        "terminal" | "term" | "shell" => Ok(AgentKind::Terminal),
        other => bail!("unknown agent runtime '{other}'"),
    }
}

fn req_str(params: &Value, key: &str) -> Result<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(String::from)
        .with_context(|| format!("missing required string field '{key}'"))
}
